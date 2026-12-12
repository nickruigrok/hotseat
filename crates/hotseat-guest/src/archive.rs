//! `hotseat-guest extract`, which opens an archive as a desktop does: the
//! `.tar.gz`, `.tgz`, `.tar.zst`, `.tzst`, `.tar.xz`, `.txz`, `.tar.bz2`,
//! `.tbz2`, `.tar` or `.zip` beside it becomes its one folder, or a folder
//! named after it; a `.gz`, `.zst`, `.xz` or `.bz2` becomes the file it
//! holds. [`crate::extract_app`] shows it as it goes.
//!
//! # Threat model
//!
//! An archive is anyone's: downloaded, mailed or dropped on the Seat. What
//! one may try, and what stops it:
//!
//! - **Writing outside its folder** ("zip slip"): an absolute path, a `..`,
//!   or a path through a link it made. Paths are taken only as plain
//!   segments, and each folder on the way is opened without following a
//!   link, so nothing is written but below the staging folder.
//! - **Links that lead outside**: a symbolic link is made last, once
//!   everything else is, and only when it is relative and, followed
//!   through the archive's other links, stays strictly inside the
//!   archive's folder: inside its one folder when that folder is what
//!   lands beside the archive, perhaps renamed. A hard link becomes a copy of the file it names,
//!   extracted before it.
//! - **Devices, pipes and sockets**: refused.
//! - **Privileges**: a file keeps only its permission bits, never setuid,
//!   setgid or sticky; a folder stays its owner's to open and change.
//! - **Exhausting the disk or memory** ("zip bombs"): at most
//!   [`MAX_EXTRACT_BYTES`] are written, in at most [`MAX_EXTRACT_ENTRIES`]
//!   items, each checked against what is left before it is written and cut
//!   off as it streams; names and headers are read within small bounds,
//!   and what a tar archive holds but isn't written (its headers' data,
//!   macOS's metadata) counts against the bytes too, in at most
//!   [`RECORDS_PER_ENTRY`] records an item. An `.xz` whose dictionary needs
//!   more than [`MAX_XZ_MEMORY_KIB`] is refused before it is allocated.
//! - **Replacing something**: it extracts into a hidden staging folder
//!   beside the archive, which then takes a free name by a rename that
//!   never replaces; a failure, or cancelling, removes the staging folder.

use std::collections::BTreeMap;
use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::FileExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bzip2::read::MultiBzDecoder;
use flate2::CrcReader;
use flate2::read::{DeflateDecoder, MultiGzDecoder};
use lzma_rust2::XzReader;
use rustix::fs::{
    AtFlags, CWD, FileType, Mode, OFlags, RenameFlags, fchmod, fstat, mkdirat, openat,
    renameat_with, statat, symlinkat, unlinkat,
};
use rustix::io::Errno;
use thiserror::Error;

use crate::files::open_dir;
use crate::files_app::{MAX_NAME_ATTEMPTS, nth_name};
use crate::trash::{self, remove_at};

/// The most an archive may write: 4 GiB, past a large developer download
/// such as an editor's `.tar.gz`.
pub const MAX_EXTRACT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// The most files, folders and links an archive may hold.
pub const MAX_EXTRACT_ENTRIES: usize = 100_000;
/// The deepest path in an archive: one less than the deepest folder
/// [`remove_at`] deletes, which removes the staging folder around it should
/// extracting fail.
const MAX_DEPTH: usize = trash::MAX_DEPTH - 1;
/// The longest name of one segment.
const MAX_SEGMENT: usize = 255;
/// The largest long name or extended header read from a tar archive.
const MAX_META_BYTES: u64 = 64 * 1024;
/// The longest symbolic link's target.
const MAX_LINK_BYTES: u64 = 4096;
/// How many links a link's target may lead through.
const MAX_LINK_HOPS: usize = 40;
/// The most tar records an item may take: its own, a GNU long name, a GNU
/// long link and a PAX header. A tar archive's records are bounded by
/// this many times [`MAX_EXTRACT_ENTRIES`], skipped ones included.
const RECORDS_PER_ENTRY: usize = 4;
/// The folder macOS adds to zip archives for its own metadata, which is
/// left out.
const MACOS_METADATA: &[u8] = b"__MACOSX";
/// The name of the folder an archive of several items extracts to, when
/// its own name leaves nothing.
const UNNAMED: &str = "Archive";
/// How much of an archive is read ahead.
const READ_AHEAD: usize = 256 * 1024;
/// How much of a file is copied at once.
const COPY_CHUNK: usize = 64 * 1024;
/// File types in a Unix mode, as zip archives made on Unix keep it.
const S_IFMT: u32 = 0o170_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFLNK: u32 = 0o120_000;
const S_IFREG: u32 = 0o100_000;
/// A zip entry's host system when it was made on Unix, which keeps a mode.
const ZIP_UNIX: u16 = 3;
/// How often extracting tells how far it has read: once this much more
/// of the archive is read, and no sooner than this after it last told.
const TELL_BYTES: u64 = 64 * 1024;
const TELL_EVERY: Duration = Duration::from_millis(50);
/// The most memory, in KiB, an `.xz` may need to decode: 128 MiB, past
/// the 65 MiB of `xz -9`, as zstd's decoder allows a window of 128 MiB.
const MAX_XZ_MEMORY_KIB: u32 = 128 * 1024;

/// Why an archive didn't extract, as a person reads it after "Couldn't
/// extract …:".
#[derive(Debug, Error)]
pub enum ExtractError {
    /// Not one of the formats this extracts.
    #[error("it isn't a kind of archive this Seat opens")]
    Unsupported,
    /// A path that is absolute, goes up with `..`, or through a link.
    #[error("it holds a path outside its folder")]
    Path,
    /// A name past the bounds of a name.
    #[error("it holds a name that's too long")]
    LongName,
    /// A symbolic link that is absolute or leads outside.
    #[error("it holds a link that leads outside its folder")]
    Link,
    /// A device, pipe or socket.
    #[error("it holds a device or a pipe")]
    Special,
    /// An item of a kind not extracted, such as a sparse file.
    #[error("it holds an item of a kind that isn't supported")]
    Entry,
    /// More than [`MAX_EXTRACT_BYTES`].
    #[error("it would take more than 4 GB")]
    TooLarge,
    /// More than [`MAX_EXTRACT_ENTRIES`].
    #[error("it holds more than 100,000 items")]
    TooMany,
    /// A zip entry that is encrypted.
    #[error("it's encrypted")]
    Encrypted,
    /// A zip entry compressed other than stored or deflated, or an `.xz`
    /// that needs more than [`MAX_XZ_MEMORY_KIB`] to decode.
    #[error("it uses a compression method that isn't supported")]
    Method,
    /// It doesn't read as its format, or a check sum doesn't match.
    #[error("it's damaged")]
    Damaged,
    /// Nothing to extract.
    #[error("it's empty")]
    Empty,
    /// Extracting was cancelled.
    #[error("it was cancelled")]
    Cancelled,
    /// Reading the archive or writing what it holds failed.
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl From<Errno> for ExtractError {
    fn from(errno: Errno) -> Self {
        Self::Io(errno.into())
    }
}

type Result<T, E = ExtractError> = std::result::Result<T, E>;

/// A failure to read the archive: what doesn't read as its format is
/// damaged; an `.xz` that needs too much memory to decode isn't supported.
fn damaged(error: io::Error) -> ExtractError {
    match error.kind() {
        io::ErrorKind::InvalidData
        | io::ErrorKind::InvalidInput
        | io::ErrorKind::UnexpectedEof
        | io::ErrorKind::Other => ExtractError::Damaged,
        io::ErrorKind::OutOfMemory | io::ErrorKind::Unsupported => ExtractError::Method,
        _ => ExtractError::Io(error),
    }
}

/// The formats, by the name's ending: a tar archive, a zip archive, or a
/// single compressed file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Tar(Codec),
    Zip,
    Single(Codec),
}

/// How a tar archive or a single file is compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Codec {
    Plain,
    Gz,
    Zst,
    Xz,
    Bz2,
}

impl Codec {
    /// `input` decompressed. Each reads every stream of a file of several
    /// concatenated, as its own tool does.
    fn decoder<'r>(self, input: impl Read + 'r) -> Result<Box<dyn Read + 'r>> {
        Ok(match self {
            Self::Plain => Box::new(input),
            Self::Gz => Box::new(MultiGzDecoder::new(input)),
            Self::Zst => Box::new(zstd::stream::read::Decoder::new(input).map_err(damaged)?),
            Self::Xz => Box::new(XzReader::new_mem_limit(
                BufReader::new(input),
                true,
                MAX_XZ_MEMORY_KIB,
            )),
            Self::Bz2 => Box::new(MultiBzDecoder::new(input)),
        })
    }
}

/// The endings, longest first where one ends another.
const SUFFIXES: &[(&str, Format)] = &[
    (".tar.gz", Format::Tar(Codec::Gz)),
    (".tgz", Format::Tar(Codec::Gz)),
    (".tar.zst", Format::Tar(Codec::Zst)),
    (".tzst", Format::Tar(Codec::Zst)),
    (".tar.xz", Format::Tar(Codec::Xz)),
    (".txz", Format::Tar(Codec::Xz)),
    (".tar.bz2", Format::Tar(Codec::Bz2)),
    (".tbz2", Format::Tar(Codec::Bz2)),
    (".tar", Format::Tar(Codec::Plain)),
    (".zip", Format::Zip),
    (".gz", Format::Single(Codec::Gz)),
    (".zst", Format::Single(Codec::Zst)),
    (".xz", Format::Single(Codec::Xz)),
    (".bz2", Format::Single(Codec::Bz2)),
];

/// The archive's format and its name without the ending, by its name in
/// any case.
fn format_of(name: &OsStr) -> Option<(Format, OsString)> {
    let bytes = name.as_bytes();
    SUFFIXES.iter().find_map(|&(suffix, format)| {
        let stem_len = bytes
            .len()
            .checked_sub(suffix.len())
            .filter(|len| *len > 0)?;
        bytes[stem_len..]
            .eq_ignore_ascii_case(suffix.as_bytes())
            .then(|| (format, OsString::from_vec(bytes[..stem_len].to_vec())))
    })
}

/// Extracts the archive at `archive` beside it: a tar or zip archive of
/// one folder as that folder, else as a folder named after the archive;
/// a `.gz`, `.zst`, `.xz` or `.bz2` as the file it holds. A name that is taken is
/// numbered: `name 2`, `name 3`…. Returns where it went.
///
/// # Errors
///
/// When the archive isn't one this extracts, is damaged or unsafe
/// ([`ExtractError`]), or reading or writing fails. Nothing is left
/// behind then.
pub fn extract(archive: &Path) -> Result<PathBuf> {
    extract_with_progress(archive, &AtomicBool::new(false), |_| {})
}

/// How far extracting has read of the archive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    /// The bytes of the archive's file read so far.
    pub read_bytes: u64,
    /// The archive file's size.
    pub total_bytes: u64,
}

/// [`extract`], telling `on_progress` how far it has read every so often
/// ([`TELL_EVERY`]), and stopping once `cancel` is set.
///
/// # Errors
///
/// As [`extract`]; [`ExtractError::Cancelled`] once cancelled, leaving
/// nothing behind.
pub fn extract_with_progress(
    archive: &Path,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(Progress),
) -> Result<PathBuf> {
    let limits = Limits {
        bytes: MAX_EXTRACT_BYTES,
        entries: MAX_EXTRACT_ENTRIES,
    };
    extract_within(archive, limits, cancel, &mut on_progress)
}

/// The most an archive may write, and in how many items.
#[derive(Debug, Clone, Copy)]
struct Limits {
    bytes: u64,
    entries: usize,
}

/// [`extract_with_progress`] within `limits`.
fn extract_within(
    archive: &Path,
    limits: Limits,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(Progress),
) -> Result<PathBuf> {
    let name = archive.file_name().ok_or(ExtractError::Unsupported)?;
    let (format, stem) = format_of(name).ok_or(ExtractError::Unsupported)?;
    let stem = if matches!(stem.as_bytes(), b"." | b"..") {
        OsString::from(UNNAMED)
    } else {
        stem
    };
    let folder = match archive.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let parent = open_dir(CWD, folder)?;
    // Without blocking, so a pipe of the name fails the check below rather
    // than waits for a writer forever; a file reads the same either way.
    let file = File::from(openat(
        &parent,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let stat = fstat(&file)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(ExtractError::Unsupported);
    }
    let mut meter = Meter {
        cancel,
        progress: Progress {
            read_bytes: 0,
            total_bytes: u64::try_from(stat.st_size).unwrap_or(0),
        },
        told: (0, None),
        on_progress,
    };
    checked(cancel)?;
    let (staging_name, root) = make_staging(&parent)?;
    // Tell the known archive size upfront so slow, small archives (like a
    // highly compressed `.zst` or a ZIP of empty files) still show it.
    meter.announce();
    let mut staging = Staging::new(root, limits, cancel);
    let filled = staging.fill(format, &stem, &file, &mut meter);
    // Read once, start to end: its pages needn't stay.
    crate::files::drop_cache(&file);
    let placed = filled
        .and_then(|()| checked(cancel))
        .and_then(|()| staging.place(&parent, &staging_name, &stem, format))
        // Whatever failed once cancelled, as a read cut off is, was that.
        .map_err(|error| {
            if cancel.load(Ordering::Relaxed) {
                ExtractError::Cancelled
            } else {
                error
            }
        });
    match placed {
        Ok(out) => Ok(folder.join(out)),
        Err(error) => {
            if let Ok(staging_name) = CString::new(staging_name.into_vec())
                && let Err(error) = remove_at(&parent, &staging_name, 0)
            {
                tracing::warn!(%error, "an archive's staging folder stays behind");
            }
            Err(error)
        }
    }
}

/// [`ExtractError::Cancelled`] once `cancel` is set.
fn checked(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(ExtractError::Cancelled)
    } else {
        Ok(())
    }
}

/// How far the archive has been read, told every so often, and whether
/// extracting is cancelled.
struct Meter<'a> {
    cancel: &'a AtomicBool,
    progress: Progress,
    /// How much was read when it was last told, and when: never yet.
    told: (u64, Option<Instant>),
    on_progress: &'a mut dyn FnMut(Progress),
}

impl<'a> Meter<'a> {
    /// Tells the initial size before reading begins, when it is known, without
    /// delaying the first read update.
    fn announce(&mut self) {
        if self.progress.total_bytes > 0 {
            (self.on_progress)(self.progress);
        }
    }

    /// Counts `read` more bytes, telling once enough more were read, and
    /// enough time passed.
    fn advance(&mut self, read: usize) {
        self.progress.read_bytes = self.progress.read_bytes.saturating_add(read as u64);
        let (bytes, at) = self.told;
        if self.progress.read_bytes - bytes >= TELL_BYTES
            && at.is_none_or(|at| at.elapsed() >= TELL_EVERY)
        {
            self.told = (self.progress.read_bytes, Some(Instant::now()));
            (self.on_progress)(self.progress);
        }
    }

    /// `inner`, part of the archive, read through the meter.
    fn reader<R: Read>(&mut self, inner: R) -> Metered<'_, 'a, R> {
        Metered { inner, meter: self }
    }
}

/// Part of the archive read through its [`Meter`]: counted, and cut off
/// once extracting is cancelled.
struct Metered<'m, 'a, R> {
    inner: R,
    meter: &'m mut Meter<'a>,
}

impl<R: Read> Read for Metered<'_, '_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        checked(self.meter.cancel).map_err(io::Error::other)?;
        let read = self.inner.read(buffer)?;
        self.meter.advance(read);
        Ok(read)
    }
}

/// Makes the hidden staging folder in `parent`, the owner's alone.
fn make_staging(parent: &OwnedFd) -> Result<(OsString, OwnedFd)> {
    let base = OsString::from(format!(".extracting-{}", std::process::id()));
    for n in 1..=MAX_NAME_ATTEMPTS {
        let name = nth_name(&base, n, true);
        match mkdirat(parent, &name, Mode::RWXU) {
            Ok(()) => return Ok((name.clone(), open_dir(parent, &name)?)),
            Err(Errno::EXIST) => {}
            Err(errno) => return Err(errno.into()),
        }
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists).into())
}

/// An archive's path as plain segments, or `None` for what is left out:
/// the archive's own folder (`./`) and macOS's metadata.
///
/// # Errors
///
/// [`ExtractError::Path`] for an absolute path, a `..`, a NUL, or one
/// deeper than [`MAX_DEPTH`]; [`ExtractError::LongName`] for a segment
/// longer than a name.
fn entry_path(bytes: &[u8]) -> Result<Option<Vec<OsString>>> {
    if bytes.starts_with(b"/") || bytes.contains(&0) {
        return Err(ExtractError::Path);
    }
    let mut segments = Vec::new();
    for segment in bytes.split(|&byte| byte == b'/') {
        match segment {
            b"" | b"." => {}
            b".." => return Err(ExtractError::Path),
            _ if segment.len() > MAX_SEGMENT => return Err(ExtractError::LongName),
            _ => segments.push(OsString::from_vec(segment.to_vec())),
        }
    }
    if segments.len() > MAX_DEPTH {
        return Err(ExtractError::Path);
    }
    let metadata = segments
        .first()
        .is_some_and(|first| first.as_bytes() == MACOS_METADATA);
    Ok((!segments.is_empty() && !metadata).then_some(segments))
}

/// Folders below the staging folder, each opened without following a
/// link, the last one kept open for the next item in it.
#[derive(Debug)]
struct Tree {
    root: OwnedFd,
    open: Option<(Vec<OsString>, OwnedFd)>,
}

impl Tree {
    /// The folder `dirs` below the root, made where it is missing.
    fn dir(&mut self, dirs: &[OsString]) -> Result<&OwnedFd> {
        if self
            .open
            .as_ref()
            .is_none_or(|(at, _)| at.as_slice() != dirs)
        {
            let mut fd = open_dir(&self.root, ".")?;
            for name in dirs {
                match mkdirat(&fd, name, Mode::from_raw_mode(0o755)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(errno) => return Err(errno.into()),
                }
                fd = open_dir(&fd, name).map_err(not_followed)?;
            }
            self.open = Some((dirs.to_vec(), fd));
        }
        self.open
            .as_ref()
            .map(|(_, fd)| fd)
            .ok_or(ExtractError::Path)
    }
}

/// A folder on the way that is a link, or a file, is a path through it.
fn not_followed(errno: Errno) -> ExtractError {
    if matches!(errno, Errno::LOOP | Errno::NOTDIR) {
        ExtractError::Path
    } else {
        errno.into()
    }
}

/// Splits a path into its folders and its name.
fn split(path: &[OsString]) -> Result<(&[OsString], &OsString)> {
    path.split_last()
        .map(|(name, dirs)| (dirs, name))
        .ok_or(ExtractError::Path)
}

/// What an archive is extracted into, and what it held so far.
#[derive(Debug)]
struct Staging<'a> {
    tree: Tree,
    /// Set once extracting is cancelled.
    cancel: &'a AtomicBool,
    /// Bytes left to write.
    budget: u64,
    entries: usize,
    max_entries: usize,
    /// The first top-level name, and whether there are others.
    top: Option<OsString>,
    several: bool,
    /// Symbolic links, made once everything else is: where, and to what.
    links: BTreeMap<Vec<OsString>, OsString>,
    buffer: Vec<u8>,
}

impl<'a> Staging<'a> {
    fn new(root: OwnedFd, limits: Limits, cancel: &'a AtomicBool) -> Self {
        Self {
            tree: Tree { root, open: None },
            cancel,
            budget: limits.bytes,
            entries: 0,
            max_entries: limits.entries,
            top: None,
            several: false,
            links: BTreeMap::new(),
            buffer: vec![0; COPY_CHUNK],
        }
    }

    /// Counts one more item at `path`, which replaces a link there.
    fn count(&mut self, path: &[OsString]) -> Result<()> {
        self.entries += 1;
        if self.entries > self.max_entries {
            return Err(ExtractError::TooMany);
        }
        if let Some(first) = path.first() {
            match &self.top {
                None => self.top = Some(first.clone()),
                Some(top) => self.several |= top != first,
            }
        }
        self.links.remove(path);
        Ok(())
    }

    /// Takes `size` bytes the archive holds but doesn't write from the
    /// budget.
    fn charge(&mut self, size: u64) -> Result<()> {
        self.budget = self
            .budget
            .checked_sub(size)
            .ok_or(ExtractError::TooLarge)?;
        Ok(())
    }

    /// A folder at `path`, which its owner may always open and change.
    fn dir(&mut self, path: &[OsString], mode: u32) -> Result<()> {
        self.count(path)?;
        let (dirs, name) = split(path)?;
        let parent = self.tree.dir(dirs)?;
        match mkdirat(parent, name, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(errno) => return Err(errno.into()),
        }
        let dir = open_dir(parent, name).map_err(not_followed)?;
        fchmod(&dir, permissions(mode) | Mode::RWXU)?;
        Ok(())
    }

    /// A file at `path` of what `data` holds: `size` bytes when the archive
    /// says, else what is left of the budget at most. A later file of the
    /// same name replaces an earlier one; nothing replaces a folder.
    fn file(
        &mut self,
        path: &[OsString],
        mode: u32,
        size: Option<u64>,
        data: &mut dyn Read,
    ) -> Result<()> {
        self.count(path)?;
        let limit = size.unwrap_or(self.budget);
        if limit > self.budget {
            return Err(ExtractError::TooLarge);
        }
        let (dirs, name) = split(path)?;
        let parent = self.tree.dir(dirs)?;
        let create = || {
            openat(
                parent,
                name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )
        };
        let fd = match create() {
            Err(Errno::EXIST) => {
                let existing = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
                if FileType::from_raw_mode(existing.st_mode) == FileType::Directory {
                    return Err(ExtractError::Path);
                }
                unlinkat(parent, name, AtFlags::empty())?;
                create()?
            }
            created => created?,
        };
        let mut out = File::from(fd);
        let written = copy(data, &mut out, limit, &mut self.buffer, self.cancel);
        crate::files::drop_cache(&out);
        let written = written?;
        if written > limit {
            return Err(if size.is_some() {
                ExtractError::Damaged
            } else {
                ExtractError::TooLarge
            });
        }
        if size.is_some_and(|size| written != size) {
            return Err(ExtractError::Damaged);
        }
        self.budget -= written;
        fchmod(&out, permissions(mode))?;
        Ok(())
    }

    /// A symbolic link at `path` to `target`, made once everything else is.
    fn symlink(&mut self, path: &[OsString], target: Vec<u8>) -> Result<()> {
        self.count(path)?;
        if target.is_empty()
            || target.len() as u64 > MAX_LINK_BYTES
            || target.starts_with(b"/")
            || target.contains(&0)
        {
            return Err(ExtractError::Link);
        }
        self.links.insert(path.to_vec(), OsString::from_vec(target));
        Ok(())
    }

    /// A hard link at `path` to the file at `target`, extracted before it:
    /// a copy of that file, with `mode`.
    fn hard_link(&mut self, path: &[OsString], mode: u32, target: &[OsString]) -> Result<()> {
        let (dirs, name) = split(target)?;
        let source = openat(
            self.tree.dir(dirs)?,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| ExtractError::Damaged)?;
        let stat = fstat(&source)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(ExtractError::Entry);
        }
        let size = u64::try_from(stat.st_size).map_err(|_| ExtractError::Damaged)?;
        self.file(path, mode, Some(size), &mut File::from(source))
    }

    /// Makes the symbolic links, each once it is known to stay inside what
    /// lands beside the archive: its one folder when that is what lands,
    /// renamed perhaps, so no link may leave it, nor name it by its name.
    fn finish(&mut self, format: Format) -> Result<()> {
        let floor = usize::from(self.one_folder(format).is_some());
        let links = std::mem::take(&mut self.links);
        for (at, target) in &links {
            checked(self.cancel)?;
            let (dirs, _) = split(at)?;
            let mut hops = 0;
            match resolve(&links, dirs.to_vec(), Path::new(target), floor, &mut hops) {
                Some(end) if end.len() > floor => {}
                _ => return Err(ExtractError::Link),
            }
        }
        for (at, target) in &links {
            checked(self.cancel)?;
            let (dirs, name) = split(at)?;
            let parent = self.tree.dir(dirs)?;
            match symlinkat(target, parent, name) {
                Err(Errno::EXIST) => {
                    let existing = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
                    if FileType::from_raw_mode(existing.st_mode) == FileType::Directory {
                        return Err(ExtractError::Link);
                    }
                    unlinkat(parent, name, AtFlags::empty())?;
                    symlinkat(target, parent, name)?;
                }
                made => made?,
            }
        }
        Ok(())
    }

    /// Fills the staging folder from `file`, an archive of `format` read
    /// through `meter`; a single compressed file is named `stem`.
    fn fill(
        &mut self,
        format: Format,
        stem: &OsStr,
        file: &File,
        meter: &mut Meter<'_>,
    ) -> Result<()> {
        match format {
            Format::Tar(codec) => self.tar(codec.decoder(meter.reader(file))?)?,
            Format::Zip => self.zip(file, meter)?,
            Format::Single(codec) => self.file(
                &[stem.to_owned()],
                0o644,
                None,
                &mut codec.decoder(meter.reader(file))?,
            )?,
        }
        if self.entries == 0 {
            return Err(ExtractError::Empty);
        }
        self.finish(format)
    }

    /// The one folder a tar or zip archive holds, which lands beside it as
    /// itself: `None` when it holds anything else at its top.
    fn one_folder(&self, format: Format) -> Option<&OsString> {
        let root = &self.tree.root;
        self.top.as_ref().filter(|top| {
            if matches!(format, Format::Single(_)) || self.several {
                return false;
            }
            match statat(root, *top, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => FileType::from_raw_mode(stat.st_mode) == FileType::Directory,
                // A link-only archive creates its top folder in `finish`.
                Err(Errno::NOENT) => self.links.keys().any(|at| at.len() > 1),
                Err(_) => false,
            }
        })
    }

    /// Puts what was extracted beside the archive, under a free name, and
    /// removes the staging folder `staging` of `parent`. Returns its name.
    fn place(
        &self,
        parent: &OwnedFd,
        staging: &OsStr,
        stem: &OsStr,
        format: Format,
    ) -> Result<OsString> {
        let root = &self.tree.root;
        let single = matches!(format, Format::Single(_));
        let (from, name, folder) = match (single, self.one_folder(format)) {
            (true, _) => (root, stem, false),
            (false, Some(top)) => (root, top.as_os_str(), true),
            (false, None) => {
                fchmod(root, Mode::from_raw_mode(0o755))?;
                return claim(parent, staging, parent, stem, true);
            }
        };
        let placed = claim(from, name, parent, name, folder)?;
        unlinkat(parent, staging, AtFlags::REMOVEDIR)?;
        Ok(placed)
    }

    /// Extracts a tar archive read from `input`. GNU long names and PAX
    /// headers are read here, within [`MAX_META_BYTES`], rather than by
    /// the `tar` crate, which reads them whole.
    ///
    /// Every record counts, against [`RECORDS_PER_ENTRY`] an item, and
    /// every byte of data the `tar` crate reads, written or not, against
    /// the budget: only files hold any.
    fn tar(&mut self, input: impl Read) -> Result<()> {
        let mut archive = tar::Archive::new(BufReader::with_capacity(READ_AHEAD, input));
        let max_records = self.max_entries.saturating_mul(RECORDS_PER_ENTRY);
        let mut records = 0_usize;
        let mut long_path = None;
        let mut long_link = None;
        let mut pax = Pax::default();
        for entry in archive.entries().map_err(damaged)?.raw(true) {
            checked(self.cancel)?;
            records += 1;
            if records > max_records {
                return Err(ExtractError::TooMany);
            }
            let mut entry = entry.map_err(damaged)?;
            let kind = entry.header().entry_type();
            if kind.is_gnu_longname()
                || kind.is_gnu_longlink()
                || kind.is_pax_local_extensions()
                || kind.is_pax_global_extensions()
            {
                self.charge(entry.size())?;
            }
            if kind.is_gnu_longname() {
                long_path = Some(meta(&mut entry)?);
                continue;
            }
            if kind.is_gnu_longlink() {
                long_link = Some(meta(&mut entry)?);
                continue;
            }
            if kind.is_pax_local_extensions() {
                pax = Pax::read(&meta(&mut entry)?)?;
                continue;
            }
            if kind.is_pax_global_extensions() {
                meta(&mut entry)?;
                continue;
            }
            let Pax { path, link, size } = std::mem::take(&mut pax);
            let path_bytes = path
                .or_else(|| long_path.take().map(trim_nul))
                .unwrap_or_else(|| entry.path_bytes().into_owned());
            let link = link
                .or_else(|| long_link.take().map(trim_nul))
                .or_else(|| entry.link_name_bytes().map(std::borrow::Cow::into_owned));
            long_path = None;
            long_link = None;
            if size.is_some_and(|size| size != entry.size()) {
                return Err(ExtractError::TooLarge);
            }
            let Some(path) = entry_path(&path_bytes)? else {
                // Left out, but read past all the same.
                self.charge(entry.size())?;
                continue;
            };
            let mode = entry.header().mode().map_err(damaged)?;
            let is_dir = kind.is_dir() || (kind.is_file() && path_bytes.ends_with(b"/"));
            if (is_dir || kind.is_symlink() || kind.is_hard_link()) && entry.size() != 0 {
                return Err(ExtractError::Damaged);
            }
            if is_dir {
                self.dir(&path, mode)?;
            } else if kind.is_file() || kind.is_contiguous() {
                let size = entry.size();
                self.file(&path, mode, Some(size), &mut entry)?;
            } else if kind.is_symlink() {
                self.symlink(&path, link.ok_or(ExtractError::Damaged)?)?;
            } else if kind.is_hard_link() {
                let target = entry_path(&link.ok_or(ExtractError::Damaged)?)?;
                self.hard_link(&path, mode, &target.ok_or(ExtractError::Path)?)?;
            } else if kind.is_character_special() || kind.is_block_special() || kind.is_fifo() {
                return Err(ExtractError::Special);
            } else {
                return Err(ExtractError::Entry);
            }
        }
        Ok(())
    }

    /// Extracts a zip archive: its central directory, then each entry from
    /// its local header, stored or deflated, checked against its CRC, its
    /// data read through `meter`.
    fn zip(&mut self, file: &File, meter: &mut Meter<'_>) -> Result<()> {
        let len = file.metadata()?.len();
        let directory = central_directory(file, len)?;
        if usize::try_from(directory.count).map_or(true, |count| count > self.max_entries) {
            return Err(ExtractError::TooMany);
        }
        let end = directory
            .start
            .checked_add(directory.len)
            .filter(|end| *end <= len)
            .ok_or(ExtractError::Damaged)?;
        let mut at = directory.start;
        for _ in 0..directory.count {
            checked(self.cancel)?;
            let entry = ZipEntry::read(file, &mut at, end)?;
            self.zip_entry(file, len, &entry, meter)?;
        }
        Ok(())
    }

    fn zip_entry(
        &mut self,
        file: &File,
        len: u64,
        entry: &ZipEntry,
        meter: &mut Meter<'_>,
    ) -> Result<()> {
        if entry.flags & 1 != 0 {
            return Err(ExtractError::Encrypted);
        }
        let unix = (entry.made_by >> 8 == ZIP_UNIX).then_some(entry.external >> 16);
        let kind = unix.map_or(0, |mode| mode & S_IFMT);
        let name: Vec<u8> = entry
            .name
            .iter()
            .map(|&byte| if byte == b'\\' { b'/' } else { byte })
            .collect();
        let is_dir = name.ends_with(b"/") || kind == S_IFDIR;
        let Some(path) = entry_path(&name)? else {
            return Ok(());
        };
        let mode = unix
            .map(|mode| mode & 0o777)
            .filter(|mode| *mode != 0)
            .unwrap_or(if is_dir { 0o755 } else { 0o644 });
        if is_dir {
            return self.dir(&path, mode);
        }
        if ![0, S_IFREG, S_IFLNK].contains(&kind) {
            return Err(ExtractError::Special);
        }
        if ![0, 8].contains(&entry.method) {
            return Err(ExtractError::Method);
        }
        let local = read_at(file, entry.offset, 30)?;
        if le32(&local, 0)? != 0x0403_4b50 {
            return Err(ExtractError::Damaged);
        }
        let start = entry
            .offset
            .checked_add(30 + u64::from(le16(&local, 26)?) + u64::from(le16(&local, 28)?))
            .filter(|start| {
                start
                    .checked_add(entry.compressed)
                    .is_some_and(|end| end <= len)
            })
            .ok_or(ExtractError::Damaged)?;
        let raw = meter.reader(At { file, pos: start }.take(entry.compressed));
        let data: Box<dyn Read + '_> = if entry.method == 8 {
            Box::new(DeflateDecoder::new(raw))
        } else {
            Box::new(raw)
        };
        let mut data = CrcReader::new(data);
        if kind == S_IFLNK {
            if entry.size > MAX_LINK_BYTES {
                return Err(ExtractError::Link);
            }
            // One byte past the most a link holds, so an entry that holds
            // more than it declares is caught rather than cut off.
            let mut target = Vec::new();
            (&mut data)
                .take(MAX_LINK_BYTES + 1)
                .read_to_end(&mut target)
                .map_err(damaged)?;
            if target.len() as u64 != entry.size || data.crc().sum() != entry.crc {
                return Err(ExtractError::Damaged);
            }
            return self.symlink(&path, target);
        }
        self.file(&path, mode, Some(entry.size), &mut data)?;
        if data.crc().sum() != entry.crc {
            return Err(ExtractError::Damaged);
        }
        Ok(())
    }
}

/// The permission bits of `mode`, without setuid, setgid or sticky.
fn permissions(mode: u32) -> Mode {
    const BITS: [Mode; 9] = [
        Mode::RUSR,
        Mode::WUSR,
        Mode::XUSR,
        Mode::RGRP,
        Mode::WGRP,
        Mode::XGRP,
        Mode::ROTH,
        Mode::WOTH,
        Mode::XOTH,
    ];
    BITS.iter()
        .zip((0..9).rev())
        .filter(|&(_, shift)| mode >> shift & 1 == 1)
        .fold(Mode::empty(), |all, (&bit, _)| all | bit)
}

/// Copies what `data` holds to `out`, reading at most one chunk past
/// `limit` and stopping when `cancel` is set. Returns how much it read.
fn copy(
    data: &mut dyn Read,
    out: &mut File,
    limit: u64,
    buffer: &mut [u8],
    cancel: &AtomicBool,
) -> Result<u64> {
    let mut data = data.take(limit.saturating_add(1));
    let mut written = 0_u64;
    loop {
        checked(cancel)?;
        let read = match data.read(buffer) {
            Ok(0) => return Ok(written),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(damaged(error)),
        };
        written += read as u64;
        if written > limit {
            return Ok(written);
        }
        out.write_all(&buffer[..read])?;
    }
}

/// Where a link in the folder `here` to `target` leads, following the
/// archive's other `links` as the kernel would; `None` when it goes up
/// past `floor` folders deep, is absolute, or loops.
fn resolve(
    links: &BTreeMap<Vec<OsString>, OsString>,
    mut here: Vec<OsString>,
    target: &Path,
    floor: usize,
    hops: &mut usize,
) -> Option<Vec<OsString>> {
    for component in target.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if here.len() <= floor {
                    return None;
                }
                here.pop();
            }
            Component::Normal(name) => {
                here.push(name.to_owned());
                if let Some(next) = links.get(&here) {
                    *hops += 1;
                    if *hops > MAX_LINK_HOPS {
                        return None;
                    }
                    here.pop();
                    here = resolve(links, here, Path::new(next), floor, hops)?;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(here)
}

/// Renames `name` in `from` to the first free name for `wanted` in `to`,
/// never over anything. Returns the name it took.
fn claim(
    from: &OwnedFd,
    name: &OsStr,
    to: &OwnedFd,
    wanted: &OsStr,
    folder: bool,
) -> Result<OsString> {
    for n in 1..=MAX_NAME_ATTEMPTS {
        let candidate = nth_name(wanted, n, folder);
        match renameat_with(from, name, to, &candidate, RenameFlags::NOREPLACE) {
            Ok(()) => return Ok(candidate),
            Err(Errno::EXIST | Errno::NOTEMPTY) => {}
            Err(errno) => return Err(errno.into()),
        }
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists).into())
}

/// The data of a tar entry that names or describes the next: at most
/// [`MAX_META_BYTES`].
fn meta(entry: &mut tar::Entry<'_, impl Read>) -> Result<Vec<u8>> {
    if entry.size() > MAX_META_BYTES {
        return Err(ExtractError::LongName);
    }
    let mut data = Vec::new();
    entry
        .take(MAX_META_BYTES)
        .read_to_end(&mut data)
        .map_err(damaged)?;
    Ok(data)
}

/// A GNU long name without the NULs it ends in.
fn trim_nul(mut name: Vec<u8>) -> Vec<u8> {
    while name.last() == Some(&0) {
        name.pop();
    }
    name
}

/// What a PAX header says of the next entry.
#[derive(Debug, Default)]
struct Pax {
    path: Option<Vec<u8>>,
    link: Option<Vec<u8>>,
    size: Option<u64>,
}

impl Pax {
    fn read(data: &[u8]) -> Result<Self> {
        let mut pax = Self::default();
        for extension in tar::PaxExtensions::new(data) {
            let extension = extension.map_err(damaged)?;
            let value = extension.value_bytes();
            match extension.key() {
                Ok("path") => pax.path = Some(value.to_vec()),
                Ok("linkpath") => pax.link = Some(value.to_vec()),
                Ok("size") => {
                    let size = extension.value().ok().and_then(|size| size.parse().ok());
                    pax.size = Some(size.ok_or(ExtractError::Damaged)?);
                }
                _ => {}
            }
        }
        Ok(pax)
    }
}

/// A zip archive's central directory: how many entries, where, how long.
#[derive(Debug)]
struct Directory {
    count: u64,
    start: u64,
    len: u64,
}

/// Finds the central directory from the end of central directory record
/// at the end of the file, and its ZIP64 record when it has one.
fn central_directory(file: &File, len: u64) -> Result<Directory> {
    const RECORD: u64 = 22;
    const MAX_COMMENT: u64 = 0xffff;
    if len < RECORD {
        return Err(ExtractError::Damaged);
    }
    let tail_len = len.min(RECORD + MAX_COMMENT);
    let tail_start = len - tail_len;
    let tail = read_at(
        file,
        tail_start,
        usize::try_from(tail_len).map_err(|_| ExtractError::Damaged)?,
    )?;
    let at = (0..=tail.len() - 22)
        .rev()
        .find(|&at| {
            le32(&tail, at).is_ok_and(|signature| signature == 0x0605_4b50)
                && le16(&tail, at + 20)
                    .is_ok_and(|comment| at + 22 + usize::from(comment) == tail.len())
        })
        .ok_or(ExtractError::Damaged)?;
    if le16(&tail, at + 4)? != 0 || le16(&tail, at + 6)? != 0 {
        return Err(ExtractError::Unsupported);
    }
    let count = le16(&tail, at + 10)?;
    let dir_len = le32(&tail, at + 12)?;
    let dir_start = le32(&tail, at + 16)?;
    if count != 0xffff && dir_len != 0xffff_ffff && dir_start != 0xffff_ffff {
        return Ok(Directory {
            count: u64::from(count),
            start: u64::from(dir_start),
            len: u64::from(dir_len),
        });
    }
    // ZIP64: its locator sits just before the record, and names where its
    // own record is.
    let record_at = tail_start + at as u64;
    let locator = read_at(
        file,
        record_at.checked_sub(20).ok_or(ExtractError::Damaged)?,
        20,
    )?;
    if le32(&locator, 0)? != 0x0706_4b50 {
        return Err(ExtractError::Damaged);
    }
    let record = read_at(file, le64(&locator, 8)?, 56)?;
    if le32(&record, 0)? != 0x0606_4b50 {
        return Err(ExtractError::Damaged);
    }
    Ok(Directory {
        count: le64(&record, 32)?,
        start: le64(&record, 48)?,
        len: le64(&record, 40)?,
    })
}

/// One entry of a zip archive's central directory.
#[derive(Debug)]
struct ZipEntry {
    made_by: u16,
    flags: u16,
    method: u16,
    crc: u32,
    compressed: u64,
    size: u64,
    external: u32,
    offset: u64,
    name: Vec<u8>,
}

impl ZipEntry {
    /// Reads the entry at `at`, before `end`, and moves `at` past it.
    fn read(file: &File, at: &mut u64, end: u64) -> Result<Self> {
        const FIXED: u64 = 46;
        let fixed = read_at(file, *at, 46)?;
        if le32(&fixed, 0)? != 0x0201_4b50 {
            return Err(ExtractError::Damaged);
        }
        let name_len = le16(&fixed, 28)?;
        let extra_len = le16(&fixed, 30)?;
        let comment_len = u64::from(le16(&fixed, 32)?);
        let name = read_at(file, *at + FIXED, usize::from(name_len))?;
        let extra = read_at(
            file,
            *at + FIXED + u64::from(name_len),
            usize::from(extra_len),
        )?;
        *at = (*at + FIXED + u64::from(name_len) + u64::from(extra_len))
            .checked_add(comment_len)
            .filter(|next| *next <= end)
            .ok_or(ExtractError::Damaged)?;
        let mut entry = Self {
            made_by: le16(&fixed, 4)?,
            flags: le16(&fixed, 8)?,
            method: le16(&fixed, 10)?,
            crc: le32(&fixed, 16)?,
            compressed: u64::from(le32(&fixed, 20)?),
            size: u64::from(le32(&fixed, 24)?),
            external: le32(&fixed, 38)?,
            offset: u64::from(le32(&fixed, 42)?),
            name,
        };
        entry.zip64(&extra)?;
        Ok(entry)
    }

    /// Takes the sizes and offset its ZIP64 extra field gives, in order,
    /// for those its own fields leave at their largest.
    fn zip64(&mut self, mut extra: &[u8]) -> Result<()> {
        while extra.len() >= 4 {
            let id = le16(extra, 0)?;
            let len = usize::from(le16(extra, 2)?);
            let data = extra.get(4..4 + len).ok_or(ExtractError::Damaged)?;
            extra = &extra[4 + len..];
            if id != 1 {
                continue;
            }
            let mut at = 0;
            for field in [&mut self.size, &mut self.compressed, &mut self.offset] {
                if *field == 0xffff_ffff {
                    *field = le64(data, at)?;
                    at += 8;
                }
            }
        }
        Ok(())
    }
}

/// `len` bytes of `file` at `at`.
fn read_at(file: &File, at: u64, len: usize) -> Result<Vec<u8>> {
    let mut buffer = vec![0; len];
    file.read_exact_at(&mut buffer, at).map_err(damaged)?;
    Ok(buffer)
}

/// Reads `file` from `pos` on.
struct At<'a> {
    file: &'a File,
    pos: u64,
}

impl Read for At<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.file.read_at(buffer, self.pos)?;
        self.pos += read as u64;
        Ok(read)
    }
}

fn le16(bytes: &[u8], at: usize) -> Result<u16> {
    bytes
        .get(at..at + 2)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u16::from_le_bytes)
        .ok_or(ExtractError::Damaged)
}

fn le32(bytes: &[u8], at: usize) -> Result<u32> {
    bytes
        .get(at..at + 4)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u32::from_le_bytes)
        .ok_or(ExtractError::Damaged)
}

fn le64(bytes: &[u8], at: usize) -> Result<u64> {
    bytes
        .get(at..at + 8)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u64::from_le_bytes)
        .ok_or(ExtractError::Damaged)
}

#[cfg(test)]
mod tests;
