//! The apps' user's Trash, as the [Trash specification] has it:
//! `.local/share/Trash` in the home, whose `files` holds what was moved
//! there and whose `info` says, for each, where it was and when. Nothing
//! runs in the background: each call does its work and returns.
//!
//! The desktop runs as root while the apps' user owns the home, so, as in
//! [`crate::files`], every path is walked one segment at a time from the
//! home's descriptor with `*at` calls that never follow a symbolic link,
//! and what root makes here is given to the home's owner.
//!
//! [Trash specification]: https://specifications.freedesktop.org/trash-spec/1.0/

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::fchown;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use hotseat_proto::MAX_FILE_SEGMENT_LEN;
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, FlockOperation, Mode, OFlags, RenameFlags, fchmod, flock, fstat,
    mkdirat, openat, renameat_with, statat, unlinkat,
};
use rustix::io::Errno;

use crate::file_uri;
use crate::files::open_dir;
use crate::files_app::{MAX_NAME_ATTEMPTS, civil_from_days, nth_name};

/// The Trash in the home, and its folders.
const TRASH: [&str; 3] = [".local", "share", "Trash"];
const FILES: &str = "files";
const INFO: &str = "info";
const INFO_SUFFIX: &str = ".trashinfo";
/// The longest an item's name in the Trash starts, so its numbered
/// `.trashinfo` still fits one path segment.
const MAX_NAME: usize = MAX_FILE_SEGMENT_LEN - INFO_SUFFIX.len() - " (1000)".len();
/// The most of a `.trashinfo` read.
const MAX_INFO: u64 = 16 * 1024;
/// The deepest folder deleted or copied.
pub(crate) const MAX_DEPTH: usize = 64;

/// Who owns what is made here: the home's owner when made as root.
type Owner = Option<(u32, u32)>;

/// An item in the Trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashEntry {
    /// Its name in the Trash.
    pub name: OsString,
    /// Where it was.
    pub original: PathBuf,
    /// When it was moved there, as `YYYY-MM-DDThh:mm:ss` in UTC: the Seat
    /// has no time zone.
    pub deleted: String,
}

/// The folder holding what is in the Trash of `home`.
#[must_use]
pub fn files_dir(home: &Path) -> PathBuf {
    TRASH
        .iter()
        .fold(home.to_path_buf(), |path, segment| path.join(segment))
        .join(FILES)
}

/// Whether `path` is something in `home` that could go to the Trash: not
/// `home` itself, nothing out of it, and neither the Trash, what is in it
/// nor a folder holding it.
#[must_use]
pub fn is_trashable(home: &Path, path: &Path) -> bool {
    inside(home, path).is_ok()
}

/// Moves `path`, in `home`, to the Trash under a name nobody there has:
/// its own, else `name (2)`, `name (3)`...
///
/// # Errors
///
/// `InvalidInput` for `home` itself, a path out of it or in the Trash, or
/// why it couldn't be moved.
pub fn move_to_trash(home: &Path, path: &Path) -> io::Result<TrashEntry> {
    let segments = inside(home, path)?;
    let (name, dirs) = segments.split_last().ok_or_else(|| invalid("no name"))?;
    let home_fd = open_dir(CWD, home)?;
    let parent = walk(&home_fd, dirs, false, None)?;
    statat(&parent, *name, AtFlags::SYMLINK_NOFOLLOW)?;
    let owner = owner(&home_fd)?;
    let trash = walk(&home_fd, &TRASH.map(OsStr::new), true, owner)?;
    lock_trash(&trash, FlockOperation::LockExclusive)?;
    let files = walk(&trash, &[OsStr::new(FILES)], true, owner)?;
    let info = walk(&trash, &[OsStr::new(INFO)], true, owner)?;
    let original: PathBuf = std::iter::once(home.as_os_str())
        .chain(segments.iter().copied())
        .collect();
    let deleted = deletion_date(SystemTime::now());
    let text = format!(
        "[Trash Info]\nPath={}\nDeletionDate={deleted}\n",
        file_uri::escape(&original)
    );
    let base = shorten(name);
    for n in 1..=MAX_NAME_ATTEMPTS {
        let unique = numbered(&base, n);
        let info_name = info_name(&unique);
        // The `.trashinfo` claims the name before anything moves.
        let fd = match openat(
            &info,
            info_name.as_os_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(fd) => fd,
            Err(Errno::EXIST) => continue,
            Err(errno) => return Err(errno.into()),
        };
        let moved = chown(&fd, owner)
            .and_then(|()| File::from(fd).write_all(text.as_bytes()))
            .and_then(|()| {
                let flags = RenameFlags::NOREPLACE;
                Ok(renameat_with(
                    &parent,
                    *name,
                    &files,
                    unique.as_os_str(),
                    flags,
                )?)
            });
        match moved {
            Ok(()) => {
                return Ok(TrashEntry {
                    name: unique,
                    original,
                    deleted,
                });
            }
            Err(error) => {
                let _ = unlinkat(&info, info_name.as_os_str(), AtFlags::empty());
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
            }
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// What is in the Trash of `home`: each item that has its `.trashinfo`.
///
/// # Errors
///
/// When the Trash is there but can't be read.
pub fn list_trash(home: &Path) -> io::Result<Vec<TrashEntry>> {
    let Some(TrashDirs {
        trash: _lock,
        files,
        info,
    }) = existing(home, FlockOperation::LockShared)?
    else {
        return Ok(Vec::new());
    };
    let mut entries = Vec::new();
    for item in Dir::read_from(&info)? {
        let Ok(item) = item else {
            continue;
        };
        let Some(name) = item
            .file_name()
            .to_bytes()
            .strip_suffix(INFO_SUFFIX.as_bytes())
            .map(OsStr::from_bytes)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        if statat(&files, name, AtFlags::SYMLINK_NOFOLLOW).is_err() {
            continue;
        }
        if let Some((original, deleted)) = read_info(&info, item.file_name()) {
            entries.push(TrashEntry {
                name: name.to_owned(),
                original,
                deleted,
            });
        }
    }
    Ok(entries)
}

/// Moves the Trash's item `name` back where it was, making the folders on
/// the way and taking the first free numbered name there rather than
/// replacing anything; returns where it went.
///
/// # Errors
///
/// `InvalidInput` for a name that isn't one plain segment, or an item
/// whose `.trashinfo` is missing, unreadable or points out of `home`; or
/// why it couldn't be moved.
pub fn restore_from_trash(home: &Path, name: &OsStr) -> io::Result<PathBuf> {
    let name = plain(name)?;
    let home_fd = open_dir(CWD, home)?;
    let TrashDirs {
        trash: _lock,
        files,
        info,
    } = existing_in(&home_fd, FlockOperation::LockExclusive)?.ok_or(io::ErrorKind::NotFound)?;
    let info_name = info_name(name);
    let (original, _) =
        read_info(&info, info_name.as_os_str()).ok_or_else(|| invalid("no trash info"))?;
    let segments = inside(home, &original)?;
    let (last, dirs) = segments.split_last().ok_or_else(|| invalid("no name"))?;
    let parent = walk(&home_fd, dirs, true, owner(&home_fd)?)?;
    let folder = is_dir(&files, name)?;
    for n in 1..=MAX_NAME_ATTEMPTS {
        let to = nth_name(last, n, folder);
        match renameat_with(&files, name, &parent, &to, RenameFlags::NOREPLACE) {
            Ok(()) => {
                let _ = unlinkat(&info, info_name.as_os_str(), AtFlags::empty());
                return Ok(original.with_file_name(to));
            }
            Err(Errno::EXIST) => {}
            Err(errno) => return Err(errno.into()),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// Deletes the Trash's item `name` for good, and its `.trashinfo`.
///
/// # Errors
///
/// `InvalidInput` for `name` that isn't one plain segment, or why it
/// couldn't be deleted.
pub fn delete_permanently(home: &Path, name: &OsStr) -> io::Result<()> {
    let name = plain(name)?;
    let home_fd = open_dir(CWD, home)?;
    let owner = owner(&home_fd)?;
    let TrashDirs {
        trash, files, info, ..
    } = existing_in(&home_fd, FlockOperation::LockExclusive)?.ok_or(io::ErrorKind::NotFound)?;
    let stat = statat(&files, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let (staged, _staging_lock) = if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
        let (staging_name, staging) = make_staging(&trash, owner)?;
        let c_name = CString::new(name.as_bytes())?;
        if let Err(errno) = renameat_with(&files, name, &staging, name, RenameFlags::NOREPLACE) {
            if errno == Errno::ACCESS {
                let mode = Mode::from_raw_mode(stat.st_mode & 0o7777);
                unlock_dir(&files, &c_name, mode | Mode::RWXU)?;
                renameat_with(&files, name, &staging, name, RenameFlags::NOREPLACE)?;
            } else {
                drop(staging);
                let _ = unlinkat(&trash, staging_name.as_c_str(), AtFlags::REMOVEDIR);
                return Err(errno.into());
            }
        }
        (Some(staging_name), Some(staging))
    } else {
        unlinkat(&files, name, AtFlags::empty())?;
        (None, None)
    };
    let info_removed = match unlinkat(&info, info_name(name).as_os_str(), AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(errno) => Err(io::Error::from(errno)),
    };
    // Release the cross-process lock before recursively deleting directories
    // so concurrent desktop/Files operations never stall behind a large delete.
    drop((files, info));
    let _ = flock(&trash, FlockOperation::Unlock);
    if let Some(staging_name) = staged {
        remove_at(&trash, &staging_name, 0)?;
    }
    info_removed
}

/// Deletes everything in the Trash for good.
///
/// Swaps `files` and `info` into a private staging directory under `flock`
/// in O(1) time, recreates fresh empty directories, releases `flock`, and
/// removes the staged tree (plus any abandoned `.emptying-*` directories)
/// completely unlocked so large empties never block concurrent Trash
/// operations on the desktop thread.
///
/// # Errors
///
/// Why something couldn't be deleted.
pub fn empty_trash(home: &Path) -> io::Result<()> {
    let home_fd = match open_dir(CWD, home) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(()),
        Err(errno) => return Err(errno.into()),
    };
    let owner = owner(&home_fd)?;
    let Some(TrashDirs {
        trash, files, info, ..
    }) = existing_in(&home_fd, FlockOperation::LockExclusive)?
    else {
        return Ok(());
    };
    let mut tried = std::collections::HashSet::new();
    let has_items = !children(&files)?.is_empty() || !children(&info)?.is_empty();
    let staged = if has_items {
        let (staging_name, staging) = make_staging(&trash, owner)?;
        drop((files, info));
        renameat_with(&trash, FILES, &staging, FILES, RenameFlags::NOREPLACE)?;
        if let Err(errno) = renameat_with(&trash, INFO, &staging, INFO, RenameFlags::NOREPLACE) {
            let _ = renameat_with(&staging, FILES, &trash, FILES, RenameFlags::NOREPLACE);
            drop(staging);
            let _ = unlinkat(&trash, staging_name.as_c_str(), AtFlags::REMOVEDIR);
            return Err(errno.into());
        }
        let _ = walk(&trash, &[OsStr::new(FILES)], true, owner)?;
        let _ = walk(&trash, &[OsStr::new(INFO)], true, owner)?;
        tried.insert(staging_name.clone());
        Some((staging_name, staging))
    } else {
        drop((files, info));
        None
    };
    let _ = flock(&trash, FlockOperation::Unlock);
    let mut first_error = None;
    if let Some((staging_name, _staging_lock)) = staged
        && let Err(error) = remove_at(&trash, &staging_name, 0)
    {
        first_error = Some(error);
    }
    if let Err(error) = sweep_abandoned(&trash, &mut tried)
        && first_error.is_none()
    {
        first_error = Some(error);
    }
    first_error.map_or(Ok(()), Err)
}

/// Whether nothing is in the Trash: one look at its `files`, cheap enough
/// for the desktop to ask now and then.
#[must_use]
pub fn is_empty(home: &Path) -> bool {
    let files = open_dir(CWD, home)
        .map_err(io::Error::from)
        .and_then(|home| walk(&home, &TRASH.map(OsStr::new), false, None))
        .and_then(|trash| walk(&trash, &[OsStr::new(FILES)], false, None));
    let Ok(files) = files else {
        return true;
    };
    Dir::read_from(&files).map_or(true, |mut entries| {
        !entries.any(|entry| {
            entry.is_ok_and(|entry| !matches!(entry.file_name().to_bytes(), b"." | b".."))
        })
    })
}

/// Deletes `name` in `dir`: a folder with everything in it, reached
/// without following a link, and made writable first should its owner
/// have made it read-only; anything else alone.
pub(crate) fn remove_at(dir: &OwnedFd, name: &CStr, depth: usize) -> io::Result<()> {
    let stat = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Ok(unlinkat(dir, name, AtFlags::empty())?);
    }
    if depth == MAX_DEPTH {
        return Err(io::Error::other("the folder is nested too deeply"));
    }
    let folder = open_removable_dir(dir, name, Mode::from_raw_mode(stat.st_mode & 0o7777))?;
    for child in children(&folder)? {
        remove_at(&folder, &child, depth + 1)?;
    }
    Ok(unlinkat(dir, name, AtFlags::REMOVEDIR)?)
}

/// Opens `name` in `dir` for removal, granting `u+rwx` without following
/// symlinks when an owned folder is unreadable (`0o000`/`0o300`) or read-only.
fn open_removable_dir(dir: &OwnedFd, name: &CStr, mode: Mode) -> io::Result<OwnedFd> {
    let folder = match open_dir(dir, name) {
        Ok(folder) => folder,
        Err(Errno::ACCESS) if !mode.contains(Mode::RWXU) => {
            unlock_dir(dir, name, mode | Mode::RWXU)?;
            open_dir(dir, name)?
        }
        Err(errno) => return Err(errno.into()),
    };
    let mode = Mode::from_raw_mode(fstat(&folder)?.st_mode & 0o7777);
    if !mode.contains(Mode::RWXU) {
        // Should this fail, deleting what is in it says why.
        let _ = fchmod(&folder, mode | Mode::RWXU);
    }
    Ok(folder)
}

#[cfg(target_os = "linux")]
fn unlock_dir(dir: &OwnedFd, name: &CStr, mode: Mode) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let pinned = openat(
        dir,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    rustix::fs::chmod(format!("/proc/self/fd/{}", pinned.as_raw_fd()), mode)?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn unlock_dir(dir: &OwnedFd, name: &CStr, mode: Mode) -> io::Result<()> {
    rustix::fs::chmodat(dir, name, mode, AtFlags::SYMLINK_NOFOLLOW)?;
    Ok(())
}

/// The names in `dir`, but `.` and `..`.
pub(crate) fn children(dir: &OwnedFd) -> io::Result<Vec<CString>> {
    Ok(Dir::read_from(dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_owned())
        .filter(|child| !matches!(child.as_bytes(), b"." | b".."))
        .collect())
}

/// Open Trash folders, keeping the `flock` on `.local/share/Trash` held
/// until unlocked or dropped so concurrent moves, restores and empties never
/// split a file from its `.trashinfo`.
struct TrashDirs {
    trash: OwnedFd,
    files: OwnedFd,
    info: OwnedFd,
}

const STAGING_PREFIX: &[u8] = b".emptying-";
const ABANDONED_BATCH: usize = 32;

/// Creates a fresh private staging directory inside `trash` held under an
/// exclusive `flock` until the returned descriptor is dropped, so active
/// empties are never touched by [`sweep_abandoned`]. Must be called while
/// holding the main exclusive `flock` on `trash`.
fn make_staging(trash: &OwnedFd, owner: Owner) -> io::Result<(CString, OwnedFd)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    for _ in 0..MAX_NAME_ATTEMPTS {
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = CString::new(format!(".emptying-{pid}-{seq}"))?;
        match mkdirat(trash, name.as_c_str(), Mode::RWXU) {
            Ok(()) => {
                let fd = open_dir(trash, name.as_c_str())?;
                chown(&fd, owner)?;
                lock_trash(&fd, FlockOperation::LockExclusive)?;
                return Ok((name, fd));
            }
            Err(Errno::EXIST) => {}
            Err(errno) => return Err(errno.into()),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// Claims up to [`ABANDONED_BATCH`] abandoned `.emptying-*` directories under
/// the main exclusive `flock` on `trash` so cleanup can never race with
/// [`make_staging`] or exhaust open file descriptors on large backlogs.
fn claim_abandoned(
    trash: &OwnedFd,
    tried: &mut std::collections::HashSet<CString>,
) -> io::Result<Vec<(CString, OwnedFd)>> {
    let mut claimed = Vec::new();
    for child in children(trash)? {
        if claimed.len() >= ABANDONED_BATCH {
            break;
        }
        if !child.as_bytes().starts_with(STAGING_PREFIX) || tried.contains(&child) {
            continue;
        }
        tried.insert(child.clone());
        let Ok(fd) = open_dir(trash, child.as_c_str()) else {
            continue;
        };
        if flock(&fd, FlockOperation::NonBlockingLockExclusive).is_err() {
            continue;
        }
        claimed.push((child, fd));
    }
    Ok(claimed)
}

/// Retries deletion of abandoned `.emptying-*` staging directories in bounded
/// batches, acquiring each batch under the main Trash lock and deleting its
/// contents unlocked.
fn sweep_abandoned(
    trash: &OwnedFd,
    tried: &mut std::collections::HashSet<CString>,
) -> io::Result<()> {
    let mut first_error = None;
    loop {
        lock_trash(trash, FlockOperation::LockExclusive)?;
        let claimed = claim_abandoned(trash, tried);
        let _ = flock(trash, FlockOperation::Unlock);
        let batch = claimed?;
        if batch.is_empty() {
            break;
        }
        for (staging_name, _staging_lock) in batch {
            if let Err(error) = remove_at(trash, &staging_name, 0)
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

fn lock_trash(trash: &OwnedFd, op: FlockOperation) -> io::Result<()> {
    loop {
        match flock(trash, op) {
            Ok(()) => return Ok(()),
            Err(Errno::INTR) => {}
            Err(errno) => return Err(errno.into()),
        }
    }
}

/// The Trash's `files` and `info` in `home`, locked with `op`, or `None`
/// while there is no Trash.
fn existing(home: &Path, op: FlockOperation) -> io::Result<Option<TrashDirs>> {
    match open_dir(CWD, home) {
        Ok(home) => existing_in(&home, op),
        Err(Errno::NOENT) => Ok(None),
        Err(errno) => Err(errno.into()),
    }
}

/// The Trash's `files` and `info` in the home `home`, locked with `op`, or
/// `None` while there is no Trash.
fn existing_in(home: &OwnedFd, op: FlockOperation) -> io::Result<Option<TrashDirs>> {
    let opened = walk(home, &TRASH.map(OsStr::new), false, None).and_then(|trash| {
        lock_trash(&trash, op)?;
        let files = open_dir(&trash, FILES)?;
        let info = open_dir(&trash, INFO)?;
        Ok(TrashDirs { trash, files, info })
    });
    match opened {
        Ok(trash) => Ok(Some(trash)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// `path`'s segments under `home`: one or more plain names, none of them
/// leading into the Trash or to a folder holding it.
fn inside<'a>(home: &Path, path: &'a Path) -> io::Result<Vec<&'a OsStr>> {
    let segments: Option<Vec<&OsStr>> = path.strip_prefix(home).ok().and_then(|rest| {
        rest.components()
            .map(|component| match component {
                Component::Normal(segment) => Some(segment),
                _ => None,
            })
            .collect()
    });
    let segments = segments
        .filter(|segments| !segments.is_empty())
        .ok_or_else(|| invalid("not in the home"))?;
    let trash = TRASH.map(OsStr::new);
    let shared = segments.len().min(trash.len());
    if segments[..shared] == trash[..shared] {
        return Err(invalid("the Trash itself"));
    }
    Ok(segments)
}

/// Opens `segments` down from `dir`, never following a link, making each
/// missing one, owned by `owner`, when `create`.
fn walk(dir: &OwnedFd, segments: &[&OsStr], create: bool, owner: Owner) -> io::Result<OwnedFd> {
    let mut dir = dir.try_clone()?;
    for segment in segments {
        let made = create
            && match mkdirat(&dir, *segment, Mode::RWXU) {
                Ok(()) => true,
                Err(Errno::EXIST) => false,
                Err(errno) => return Err(errno.into()),
            };
        let next = open_dir(&dir, *segment)?;
        if made {
            chown(&next, owner)?;
        }
        dir = next;
    }
    Ok(dir)
}

/// The home's owner, when the guest runs as root.
fn owner(home: &OwnedFd) -> io::Result<Owner> {
    if !rustix::process::getuid().is_root() {
        return Ok(None);
    }
    let stat = fstat(home)?;
    Ok(Some((stat.st_uid, stat.st_gid)))
}

fn chown(fd: impl AsFd, owner: Owner) -> io::Result<()> {
    if let Some((uid, gid)) = owner {
        fchown(fd, Some(uid), Some(gid))?;
    }
    Ok(())
}

/// Whether `name` in `dir` is a folder, not following a link.
fn is_dir(dir: &OwnedFd, name: &OsStr) -> io::Result<bool> {
    let stat = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    Ok(FileType::from_raw_mode(stat.st_mode) == FileType::Directory)
}

/// Where the `.trashinfo` of `name` and when it was deleted, from the
/// `.trashinfo` `info_name` in `info`: a regular file, read without
/// following a link or waiting on a FIFO, and only so much of it.
fn read_info(info: &OwnedFd, info_name: impl rustix::path::Arg) -> Option<(PathBuf, String)> {
    let fd = openat(
        info,
        info_name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    if FileType::from_raw_mode(fstat(&fd).ok()?.st_mode) != FileType::RegularFile {
        return None;
    }
    let mut text = String::new();
    File::from(fd)
        .take(MAX_INFO)
        .read_to_string(&mut text)
        .ok()?;
    parse_info(&text)
}

/// A `.trashinfo`'s absolute `Path` and its `DeletionDate`.
fn parse_info(text: &str) -> Option<(PathBuf, String)> {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    if lines.next()? != "[Trash Info]" {
        return None;
    }
    let (mut path, mut deleted) = (None, String::new());
    for line in lines.take_while(|line| !line.starts_with('[')) {
        if let Some(value) = line.strip_prefix("Path=") {
            path = file_uri::unescape(value.as_bytes());
        } else if let Some(value) = line.strip_prefix("DeletionDate=") {
            value.clone_into(&mut deleted);
        }
    }
    let path = path.filter(|path| !path.contains(&0))?;
    let path = PathBuf::from(OsString::from_vec(path));
    path.is_absolute().then_some((path, deleted))
}

/// `name` when it is one plain segment a file can be called.
fn plain(name: &OsStr) -> io::Result<&OsStr> {
    let bytes = name.as_bytes();
    let plain = !matches!(bytes, b"" | b"." | b"..")
        && bytes.len() <= MAX_FILE_SEGMENT_LEN
        && !bytes.contains(&b'/')
        && !bytes.contains(&0);
    if plain {
        Ok(name)
    } else {
        Err(invalid("not a plain file name"))
    }
}

/// `name` cut to [`MAX_NAME`] bytes: on a character's boundary when it is
/// UTF-8, else just there.
fn shorten(name: &OsStr) -> OsString {
    let bytes = name.as_bytes();
    let end = name.to_str().map_or(bytes.len().min(MAX_NAME), |text| {
        text.floor_char_boundary(MAX_NAME)
    });
    OsString::from_vec(bytes[..end].to_vec())
}

/// The `n`th name tried in the Trash: `name`, then `name (2)`...
fn numbered(name: &OsStr, n: u32) -> OsString {
    let mut numbered = name.to_owned();
    if n > 1 {
        numbered.push(format!(" ({n})"));
    }
    numbered
}

fn info_name(name: &OsStr) -> OsString {
    let mut info = name.to_owned();
    info.push(INFO_SUFFIX);
    info
}

/// `now` as a `.trashinfo`'s `DeletionDate`, in UTC.
fn deletion_date(now: SystemTime) -> String {
    let seconds = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let (days, time) = (seconds / 86_400, seconds % 86_400);
    let (year, month, day) = civil_from_days(i64::try_from(days).unwrap_or(0));
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        time / 3600,
        time / 60 % 60,
        time % 60
    )
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::Duration;

    use super::*;

    /// A fresh home with `outside` beside it, deleted when dropped.
    struct Home(PathBuf);

    impl Home {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("hotseat-trash-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(path.join("home/Files")).expect("home");
            fs::create_dir_all(path.join("outside")).expect("outside");
            Self(path)
        }

        fn home(&self) -> PathBuf {
            self.0.join("home")
        }

        fn file(&self, path: &str, text: &str) -> PathBuf {
            let path = self.home().join(path);
            fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
            fs::write(&path, text).expect("writes");
            path
        }

        fn trash(&self, path: impl AsRef<Path>) -> PathBuf {
            files_dir(&self.home()).join(path)
        }

        fn info(&self, name: &str) -> PathBuf {
            files_dir(&self.home())
                .with_file_name(INFO)
                .join(format!("{name}{INFO_SUFFIX}"))
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn an_item_goes_to_the_trash_under_a_free_name_and_comes_back() {
        let home = Home::new("round-trip");
        assert!(is_empty(&home.home()));
        assert_eq!(list_trash(&home.home()).expect("lists"), []);
        let report = home.file("Files/q1 report%.txt", "one");
        let first = move_to_trash(&home.home(), &report).expect("trashed");
        assert_eq!(first.name, "q1 report%.txt");
        assert_eq!(first.original, report);
        assert!(!report.exists());
        assert!(!is_empty(&home.home()));
        let info = fs::read_to_string(home.info("q1 report%.txt")).expect("info");
        let path = home.home().join("Files/q1%20report%25.txt");
        assert_eq!(
            info,
            format!(
                "[Trash Info]\nPath={}\nDeletionDate={}\n",
                path.display(),
                first.deleted
            )
        );
        assert_eq!(first.deleted.len(), "2026-12-10T09:41:00".len());

        home.file("Files/q1 report%.txt", "two");
        let second = move_to_trash(&home.home(), &report).expect("trashed");
        assert_eq!(second.name, "q1 report%.txt (2)");
        assert_eq!(
            fs::read_to_string(home.trash(&second.name)).expect("kept"),
            "two"
        );
        let mut listed = list_trash(&home.home()).expect("lists");
        listed.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(listed, [first.clone(), second.clone()]);

        assert_eq!(
            restore_from_trash(&home.home(), &first.name).expect("restored"),
            report
        );
        assert_eq!(fs::read_to_string(&report).expect("back"), "one");
        assert!(!home.info(&first.name.to_string_lossy()).exists());
        // Its place taken, the other comes back beside it.
        assert_eq!(
            restore_from_trash(&home.home(), &second.name).expect("restored"),
            home.home().join("Files/q1 report% 2.txt")
        );
        assert!(is_empty(&home.home()));
    }

    #[test]
    fn restoring_makes_the_folders_on_the_way_again() {
        let home = Home::new("restore-parent");
        let note = home.file("Desktop/Projects/a/note.md", "note");
        let item = move_to_trash(&home.home(), &note).expect("trashed");
        fs::remove_dir_all(home.home().join("Desktop/Projects")).expect("removed");
        assert_eq!(
            restore_from_trash(&home.home(), &item.name).expect("restored"),
            note
        );
        assert_eq!(fs::read_to_string(&note).expect("back"), "note");
    }

    #[test]
    fn only_what_is_in_the_home_and_not_the_trash_goes_to_it() {
        let home = Home::new("refused");
        fs::write(home.0.join("outside/secret"), "secret").expect("writes");
        let note = home.file("note.txt", "note");
        move_to_trash(&home.home(), &note).expect("trashed");
        let trash = files_dir(&home.home());
        for refused in [
            home.home(),
            home.0.join("outside/secret"),
            home.home().join("../outside/secret"),
            home.home().join(".local"),
            home.home().join(".local/share/Trash"),
            trash.join("note.txt"),
            PathBuf::from("Files/note.txt"),
        ] {
            let error = move_to_trash(&home.home(), &refused).expect_err("refused");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{refused:?}");
        }
        assert!(home.0.join("outside/secret").exists());
        // A link on the way is never followed out of the home.
        symlink(home.0.join("outside"), home.home().join("out")).expect("symlink");
        assert!(move_to_trash(&home.home(), &home.home().join("out/secret")).is_err());
        assert!(home.0.join("outside/secret").exists());
        for refused in ["", ".", "..", "a/b", "../note.txt"] {
            assert!(restore_from_trash(&home.home(), OsStr::new(refused)).is_err());
            assert!(delete_permanently(&home.home(), OsStr::new(refused)).is_err());
        }
    }

    #[test]
    fn a_trashinfo_pointing_out_of_the_home_or_not_a_file_is_refused() {
        let home = Home::new("bad-info");
        let note = home.file("note.txt", "note");
        let item = move_to_trash(&home.home(), &note).expect("trashed");
        let info = home.info("note.txt");
        fs::write(&info, "[Trash Info]\nPath=/etc/passwd\nDeletionDate=x\n").expect("writes");
        let error = restore_from_trash(&home.home(), &item.name).expect_err("out of the home");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(home.trash("note.txt").exists(), "it stays in the Trash");

        fs::remove_file(&info).expect("removed");
        let made = std::process::Command::new("mkfifo")
            .arg(&info)
            .status()
            .expect("mkfifo runs");
        assert!(made.success());
        assert_eq!(
            list_trash(&home.home()).expect("lists"),
            [],
            "a FIFO is skipped"
        );
        assert!(restore_from_trash(&home.home(), &item.name).is_err());

        assert_eq!(parse_info("Path=/a\n"), None, "no header");
        assert_eq!(parse_info("[Trash Info]\nPath=a/b\n"), None, "relative");
        assert_eq!(parse_info("[Trash Info]\nPath=/a%00b\n"), None, "a NUL");
        assert_eq!(
            parse_info(
                "[Trash Info]\nDeletionDate=2026-01-02T03:04:05\nPath=/a%20b\n[Other]\nPath=/c"
            ),
            Some((PathBuf::from("/a b"), "2026-01-02T03:04:05".to_owned()))
        );
    }

    #[test]
    fn emptying_and_deleting_remove_read_only_folders_for_good() {
        let home = Home::new("empty");
        home.file("Files/locked/inner/a.txt", "a");
        let folder = home.home().join("Files/locked");
        let locked = move_to_trash(&home.home(), &folder).expect("trashed");
        for dir in ["locked/inner", "locked"] {
            fs::set_permissions(home.trash(dir), fs::Permissions::from_mode(0o500)).expect("chmod");
        }
        let note = move_to_trash(&home.home(), &home.file("note.txt", "n")).expect("trashed");

        delete_permanently(&home.home(), &note.name).expect("deleted");
        assert!(!home.trash("note.txt").exists());
        assert!(!home.info("note.txt").exists());
        assert_eq!(list_trash(&home.home()).expect("lists"), [locked]);

        empty_trash(&home.home()).expect("emptied");
        assert!(is_empty(&home.home()));
        assert_eq!(fs::read_dir(home.trash("")).expect("files").count(), 0);
        assert_eq!(
            fs::read_dir(home.trash("").with_file_name(INFO))
                .expect("info")
                .count(),
            0
        );
        empty_trash(&Home::new("no-trash").home()).expect("nothing to empty");
    }

    #[test]
    fn a_long_name_is_cut_so_its_trashinfo_still_fits() {
        let home = Home::new("long");
        let name = format!("{}.txt", "é".repeat(125));
        assert!(name.len() <= MAX_FILE_SEGMENT_LEN);
        let first = move_to_trash(&home.home(), &home.file(&name, "1")).expect("trashed");
        let second = move_to_trash(&home.home(), &home.file(&name, "2")).expect("trashed");
        for item in [&first, &second] {
            let info = info_name(&item.name);
            assert!(info.len() <= MAX_FILE_SEGMENT_LEN, "{}", info.len());
            assert!(item.name.to_str().is_some(), "cut on a character");
        }
        assert_eq!(second.name, numbered(&first.name, 2));
        let restored = restore_from_trash(&home.home(), &first.name).expect("restored");
        assert_eq!(restored, home.home().join(&name), "under its own name");
    }

    #[test]
    fn a_long_name_that_isnt_utf8_is_cut_where_it_must_be() {
        let name = OsString::from_vec(vec![0x80; 240]);
        let short = shorten(&name);
        assert_eq!(short.len(), MAX_NAME);
        assert!(plain(&short).is_ok(), "a name a file can have");
        assert_eq!(shorten(OsStr::new("a.txt")), "a.txt");
        // macOS refuses names that aren't UTF-8.
        if cfg!(target_os = "linux") {
            let home = Home::new("bytes");
            let path = home.home().join(&name);
            fs::write(&path, "x").expect("write");
            let item = move_to_trash(&home.home(), &path).expect("trashed");
            assert_eq!(item.name, short);
            assert_eq!(item.original, path);
        }
    }

    #[test]
    fn only_what_is_in_the_home_and_out_of_the_trash_is_trashable() {
        let home = Path::new("/home/seat");
        assert!(is_trashable(home, &home.join("Files/a.txt")));
        assert!(is_trashable(home, &home.join(".local/state")));
        for refused in [
            "",
            ".local",
            ".local/share",
            ".local/share/Trash",
            ".local/share/Trash/files/a",
        ] {
            assert!(!is_trashable(home, &home.join(refused)), "{refused}");
        }
        assert!(!is_trashable(home, Path::new("/etc/passwd")));
    }

    #[test]
    fn deletion_dates_are_utc_timestamps() {
        let at = UNIX_EPOCH + Duration::from_secs(1_773_300_001);
        assert_eq!(deletion_date(at), "2026-03-12T07:20:01");
        assert_eq!(deletion_date(UNIX_EPOCH), "1970-01-01T00:00:00");
    }

    #[test]
    fn unreadable_owned_folders_empty_from_trash() {
        use std::os::unix::fs::PermissionsExt;
        let home = Home::new("unreadable");
        // Top-level unreadable folder (mode 0300: movable across directories,
        // but open_dir fails with EACCES before unlock_dir grants u+rwx).
        let locked300 = home.home().join("locked300");
        fs::create_dir(&locked300).expect("mkdir");
        fs::write(locked300.join("inner.txt"), "secret").expect("write");
        fs::set_permissions(&locked300, fs::Permissions::from_mode(0o300)).expect("chmod");
        move_to_trash(&home.home(), &locked300).expect("trashed 0300");

        // Nested 0000 folder inside a movable parent (zero permissions at all).
        let parent = home.home().join("parent");
        let locked000 = parent.join("locked000");
        fs::create_dir_all(&locked000).expect("mkdir");
        fs::write(locked000.join("inner.txt"), "secret").expect("write");
        fs::set_permissions(&locked000, fs::Permissions::from_mode(0o000)).expect("chmod");
        move_to_trash(&home.home(), &parent).expect("trashed 0000 parent");

        empty_trash(&home.home()).expect("emptied");
        assert!(is_empty(&home.home()));
    }

    #[test]
    fn concurrent_trash_and_empty_never_leave_unrestorable_files() {
        let home = Home::new("concurrent");
        let root = home.home();
        let files: Vec<PathBuf> = (0..30)
            .map(|i| {
                let path = root.join(format!("item-{i}.txt"));
                fs::write(&path, format!("data-{i}")).expect("write");
                path
            })
            .collect();
        let root_empty = root.clone();
        let emptier = std::thread::spawn(move || {
            for _ in 0..30 {
                empty_trash(&root_empty).expect("empty");
            }
        });
        for path in files {
            move_to_trash(&root, &path).expect("trash");
        }
        emptier.join().expect("joined");
        let listed = list_trash(&root).expect("listed");
        let in_files: Vec<_> = fs::read_dir(files_dir(&root))
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .collect();
        assert_eq!(
            in_files.len(),
            listed.len(),
            "every remaining file in Trash/files must have its .trashinfo"
        );
    }

    #[test]
    fn empty_trash_sweeps_abandoned_staging_dirs_and_skips_active_ones() {
        let home = Home::new("sweep");
        let root = home.home();
        let path = root.join("seed.txt");
        fs::write(&path, "x").expect("write");
        move_to_trash(&root, &path).expect("trash");
        empty_trash(&root).expect("initial empty");

        let trash_root = root.join(".local/share/Trash");
        // Create more than ABANDONED_BATCH stale dirs to exercise multi-batch sweeping.
        let stale: Vec<PathBuf> = (0..ABANDONED_BATCH + 8)
            .map(|i| {
                let dir = trash_root.join(format!(".emptying-stale-{i}"));
                fs::create_dir_all(dir.join("files")).expect("mkdir");
                fs::write(dir.join("files/leftover.txt"), "old").expect("write");
                dir
            })
            .collect();

        let active = trash_root.join(".emptying-active");
        fs::create_dir_all(&active).expect("mkdir");
        let active_fd = open_dir(CWD, &active).expect("open");
        lock_trash(&active_fd, FlockOperation::LockExclusive).expect("lock");

        // Even with fresh files/info empty, empty_trash sweeps abandoned
        // staging dirs in bounded batches while leaving actively locked ones untouched.
        empty_trash(&root).expect("sweep");
        assert!(
            stale.iter().all(|dir| !dir.exists()),
            "all abandoned staging dirs must be removed across batches"
        );
        assert!(active.exists(), "actively locked staging dir must remain");
        drop(active_fd);

        empty_trash(&root).expect("sweep after unlock");
        assert!(!active.exists(), "unlocked staging dir is now swept");
    }
}
