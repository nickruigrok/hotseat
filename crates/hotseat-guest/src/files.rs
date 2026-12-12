//! Files the host puts on the Seat and gets from it, confined to one
//! directory: the Seat user's home, so `Documents/report.pdf` is the file
//! Files shows there. No path reaches a hidden file or folder
//! ([`file_path_segments`] refuses a segment starting with `.`), so the
//! person's dotfiles and settings stay out of reach. Files staged for a
//! drop on the screen go to a hidden folder of the guest's own instead
//! ([`FilesRoot::drops`]), so they land only where they are dropped.
//!
//! The guest runs as root while apps, as the `seat` user, own the
//! directory, so anything in it may be a trap: a symbolic link out of it, a
//! FIFO that blocks a reader, a hard link to a file only root may read.
//! Every path is therefore resolved one segment at a time from the
//! directory's own descriptor, with `*at` calls that never follow a
//! symbolic link, and only a regular file the `seat` user owns is read. A
//! file is written under a fresh temporary name and renamed over the
//! target, so nobody ever reads half of it; a write that mustn't replace
//! anything renames without replacing, so it never races another.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::fchown;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use hotseat_proto::{FileOutcome, MAX_FILE_BYTES, file_path_segments};
use rustix::fs::{
    AtFlags, CWD, FileType, Mode, OFlags, RenameFlags, fstat, mkdirat, openat, renameat_with,
    statat, unlinkat,
};
use rustix::io::Errno;

use crate::file_uri;
use crate::init::{SeatUser, seat_home};

/// Lets go of what of `file` the kernel keeps cached once it was read or
/// written through, start to end, so moving a large file doesn't hold the
/// Seat's memory: written pages it starts writing out, and drops once
/// clean. Nothing is lost; a failure is no matter.
pub(crate) fn drop_cache(file: impl AsFd) {
    #[cfg(target_os = "linux")]
    {
        let _ = rustix::fs::fadvise(file, 0, None, rustix::fs::Advice::DontNeed);
    }
    #[cfg(not(target_os = "linux"))]
    drop(file);
}

/// The hidden folder, from the home, that files staged for a drop wait
/// in: on the home's own file system, so a drop moves them out whole.
/// The files directory under the apps' home for staged host drops.
const DROPS: &[&str] = &[".cache", "hotseat-drops"];

/// Whether `path` sits inside `home`'s ephemeral staged host-drop folder.
#[must_use]
pub(crate) fn is_staged_drop(home: &Path, path: &Path) -> bool {
    let mut drops = home.to_path_buf();
    for segment in DROPS {
        drops.push(segment);
    }
    path.starts_with(drops)
}
/// How long a staged drop is kept, for an app that only opens it, such as
/// a browser that uploads it when its form is sent.
const DROP_TTL: Duration = Duration::from_hours(24);
/// The most staged drops kept: past it, the oldest go.
const MAX_DROPS: usize = 64;
/// What a file being written is called until it is renamed into place.
const TEMP_PREFIX: &str = ".hotseat-upload-";
/// Temporary names tried before giving up, should something hold them.
const TEMP_ATTEMPTS: usize = 8;
/// The largest file, as a file size.
const MAX_BYTES: u64 = MAX_FILE_BYTES as u64;

/// Tells temporary names apart.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The directory files go to and come from, and who owns what is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesRoot {
    dir: PathBuf,
    owner: Option<SeatUser>,
    /// The folders below `dir`, walked from it, that are the root: none, or
    /// [`DROPS`].
    inner: &'static [&'static str],
}

/// Why a transfer failed, as a [`FileOutcome::Err`].
#[derive(Debug)]
struct Failure {
    code: &'static str,
    message: String,
}

impl Failure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn too_large() -> Self {
        Self::new(
            "payload_too_large",
            format!("a file holds at most {MAX_FILE_BYTES} bytes"),
        )
    }
}

impl From<Errno> for Failure {
    fn from(errno: Errno) -> Self {
        match errno {
            Errno::NOENT => Self::new("file_not_found", "no such file"),
            Errno::LOOP => Self::new("invalid_path", "the path runs through a symbolic link"),
            Errno::NOTDIR => Self::new("invalid_path", "a part of the path is not a directory"),
            Errno::ISDIR => Self::new("invalid_path", "the path names a directory"),
            Errno::NAMETOOLONG => Self::new("invalid_path", "the path is too long"),
            Errno::ACCESS | Errno::PERM => {
                Self::new("permission_denied", io::Error::from(errno).to_string())
            }
            _ => Self::new("file_failed", io::Error::from(errno).to_string()),
        }
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        match error.raw_os_error() {
            Some(raw) => Errno::from_raw_os_error(raw).into(),
            None => Self::new("file_failed", error.to_string()),
        }
    }
}

fn outcome(result: Result<FileOutcome, Failure>) -> FileOutcome {
    result.unwrap_or_else(|failure| FileOutcome::Err {
        code: failure.code.to_owned(),
        message: failure.message,
    })
}

/// Opens the directory `path` names in `dir`, refusing a symbolic link.
pub(crate) fn open_dir(dir: impl AsFd, path: impl rustix::path::Arg) -> Result<OwnedFd, Errno> {
    openat(
        dir,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// Opens the folder at `path`, `home` or a real folder in it: walked from
/// `home` one plain segment at a time, never through a link, each folder on
/// the way passing `check`.
///
/// # Errors
///
/// `PermissionDenied` for a path out of `home`, `InvalidInput` for one that
/// isn't plain, or why a folder on the way couldn't be opened or failed
/// `check`: a link or a file in its place among them.
pub(crate) fn open_home_folder(
    home: &Path,
    path: &Path,
    check: impl Fn(&OwnedFd) -> io::Result<()>,
) -> io::Result<OwnedFd> {
    let rest = path.strip_prefix(home).map_err(|_| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "only a folder in the home folder can be opened",
        )
    })?;
    let open = |at: &dyn AsFd, segment: &OsStr| -> io::Result<OwnedFd> {
        let dir = open_dir(at, segment)?;
        check(&dir)?;
        Ok(dir)
    };
    let mut dir = open(&CWD, home.as_os_str())?;
    for segment in rest.components() {
        let Component::Normal(segment) = segment else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a plain path",
            ));
        };
        dir = open(&dir, segment)?;
    }
    Ok(dir)
}

impl FilesRoot {
    /// Files in `dir`, owned by `owner` when the guest writes them as root.
    #[must_use]
    pub fn new(dir: PathBuf, owner: Option<SeatUser>) -> Self {
        Self {
            dir,
            owner,
            inner: &[],
        }
    }

    /// The apps' home.
    #[must_use]
    pub fn default_dir(user: Option<SeatUser>) -> PathBuf {
        seat_home(user)
    }

    /// The directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Where files staged for a drop wait, `.cache/hotseat-drops` in the
    /// directory: made on the first, each folder on the way walked from
    /// the directory without following a link, the apps' user's.
    #[must_use]
    pub fn drops(&self) -> Self {
        Self {
            inner: DROPS,
            ..self.clone()
        }
    }

    /// The root's own path: the directory, or a folder in it.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.inner
            .iter()
            .fold(self.dir.clone(), |path, name| path.join(name))
    }

    /// Stages `data` for a drop at `path` in [`FilesRoot::drops`], never over
    /// a file already there, after clearing out drops past [`DROP_TTL`] or
    /// [`MAX_DROPS`] so the folder never grows without bound.
    #[must_use]
    pub fn stage_drop(&self, path: &str, data: &[u8], now: SystemTime) -> FileOutcome {
        let drops = self.drops();
        drops.sweep(now);
        drops.put(path, data, true)
    }

    /// Removes the folders in the root older than [`DROP_TTL`] at `now`,
    /// then the oldest past [`MAX_DROPS`]: whatever is in them, never
    /// through a link. A drop's own folder is made just before its files,
    /// so one being staged is the newest and stays.
    fn sweep(&self, now: SystemTime) {
        let Ok(root) = self.open_root(false) else {
            return;
        };
        let Ok(names) = crate::trash::children(&root) else {
            return;
        };
        let mut aged: Vec<(SystemTime, std::ffi::CString)> = names
            .into_iter()
            .filter_map(|name| {
                let stat = statat(&root, name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW).ok()?;
                Some((crate::files_app::stat_mtime(&stat), name))
            })
            .collect();
        aged.sort_by_key(|(changed, _)| std::cmp::Reverse(*changed));
        for (index, (changed, name)) in aged.iter().enumerate() {
            let stale = now.duration_since(*changed).is_ok_and(|age| age > DROP_TTL);
            if stale || index >= MAX_DROPS {
                let _ = crate::trash::remove_at(&root, name, 0);
            }
        }
    }

    /// Opens the folder holding the regular file at `path` and names it, as
    /// [`FilesRoot::get`] would read it: the Seat user's, reached through no
    /// link. So the file can be moved out whole, with `renameat`.
    ///
    /// # Errors
    ///
    /// Why it can't be moved.
    pub(crate) fn open_parent<'a>(&self, path: &'a str) -> io::Result<(OwnedFd, &'a str)> {
        let failed = |failure: Failure| io::Error::other(failure.message);
        let segments = segments(path).map_err(failed)?;
        let Some((name, dirs)) = segments.split_last() else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let dir = self
            .walk(self.open_root(false).map_err(failed)?, dirs, false)
            .map_err(failed)?;
        let stat = statat(&dir, *name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the path is not a regular file",
            ));
        }
        if let Some(owner) = self.owner
            && stat.st_uid != owner.uid
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok((dir, name))
    }

    /// Writes `data` to `path`, relative to the directory, making the
    /// directories on the way: all of it or, on failure, nothing. With
    /// `no_replace`, anything already at `path` stays, and the write fails
    /// with `file_exists`.
    #[must_use]
    pub fn put(&self, path: &str, data: &[u8], no_replace: bool) -> FileOutcome {
        outcome(
            self.try_put(path, data, no_replace)
                .map(|bytes| FileOutcome::PutOk { bytes }),
        )
    }

    /// Reads the regular file at `path`, relative to the directory.
    #[must_use]
    pub fn get(&self, path: &str) -> FileOutcome {
        outcome(self.try_get(path).map(|data| FileOutcome::GetOk { data }))
    }

    fn try_put(&self, path: &str, data: &[u8], no_replace: bool) -> Result<u64, Failure> {
        let segments = segments(path)?;
        let Some((name, dirs)) = segments.split_last() else {
            return Err(Failure::new("invalid_path", "the path is empty"));
        };
        if data.len() > MAX_FILE_BYTES {
            return Err(Failure::too_large());
        }
        let dir = self.walk(self.open_root(true)?, dirs, true)?;
        match statat(&dir, *name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) if no_replace => {
                return Err(Failure::new("file_exists", "a file is already there"));
            }
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Directory => {
                return Err(Errno::ISDIR.into());
            }
            Ok(_) | Err(Errno::NOENT) => {}
            Err(errno) => return Err(errno.into()),
        }
        let (temp, mut file) = create_temp(&dir)?;
        let flags = if no_replace {
            RenameFlags::NOREPLACE
        } else {
            RenameFlags::empty()
        };
        let written = file
            .write_all(data)
            .inspect(|()| drop_cache(&file))
            .map_err(Failure::from)
            .and_then(|()| self.chown(&file))
            .and_then(|()| {
                // A symbolic link or FIFO there is replaced, never followed.
                match renameat_with(&dir, temp.as_str(), &dir, *name, flags) {
                    Err(Errno::EXIST) => {
                        Err(Failure::new("file_exists", "a file is already there"))
                    }
                    renamed => renamed.map_err(Failure::from),
                }
            });
        if written.is_err() {
            let _ = unlinkat(&dir, temp.as_str(), AtFlags::empty());
        }
        written.map(|()| u64::try_from(data.len()).unwrap_or(MAX_BYTES))
    }

    /// Checks that `path`, relative to the directory, is a regular file
    /// the host may get, as [`FilesRoot::get`] would read it.
    ///
    /// # Errors
    ///
    /// Why it can't be got.
    pub fn check(&self, path: &str) -> Result<(), String> {
        self.open_file(path)
            .map(drop)
            .map_err(|failure| failure.message)
    }

    /// `paths`, relative to the directory, as a `text/uri-list` of `file:`
    /// URIs (RFC 8089), one per line ending in CRLF: what an app is handed
    /// for files dropped on it. Paths [`file_path_segments`] refuses are
    /// left out; `None` when none is left.
    #[must_use]
    pub fn uri_list(&self, paths: &[String]) -> Option<Vec<u8>> {
        let root = self.path();
        let list = file_uri::uri_list(paths.iter().filter_map(|path| {
            let segments = file_path_segments(path).ok()?;
            Some(
                std::iter::once(root.as_os_str())
                    .chain(segments.iter().map(OsStr::new))
                    .collect::<PathBuf>(),
            )
        }));
        (!list.is_empty()).then_some(list)
    }

    fn try_get(&self, path: &str) -> Result<Vec<u8>, Failure> {
        let file = File::from(self.open_file(path)?);
        let mut data = Vec::new();
        let read = (&file).take(MAX_BYTES + 1).read_to_end(&mut data);
        drop_cache(&file);
        read?;
        if data.len() > MAX_FILE_BYTES {
            return Err(Failure::too_large());
        }
        Ok(data)
    }

    /// Opens the regular file at `path` for reading: one the Seat user
    /// owns, no larger than [`MAX_FILE_BYTES`], reached through no symbolic
    /// link.
    fn open_file(&self, path: &str) -> Result<OwnedFd, Failure> {
        let segments = segments(path)?;
        let Some((name, dirs)) = segments.split_last() else {
            return Err(Failure::new("invalid_path", "the path is empty"));
        };
        let dir = self.walk(self.open_root(false)?, dirs, false)?;
        // Without `NONBLOCK`, opening a FIFO waits for a writer.
        let fd = openat(
            &dir,
            *name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let stat = fstat(&fd)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(Failure::new(
                "invalid_path",
                "the path is not a regular file",
            ));
        }
        // A hard link to a file the apps can't read stays unread.
        if let Some(owner) = self.owner
            && stat.st_uid != owner.uid
        {
            return Err(Failure::new(
                "permission_denied",
                "the file isn't the Seat user's",
            ));
        }
        if u64::try_from(stat.st_size).map_or(true, |size| size > MAX_BYTES) {
            return Err(Failure::too_large());
        }
        Ok(fd)
    }

    /// Opens the root, making it when `create` and it isn't there: the
    /// directory, then each of its `inner` folders walked from it. None is
    /// ever followed if it is a symbolic link: an app could put one in its
    /// place.
    fn open_root(&self, create: bool) -> Result<OwnedFd, Failure> {
        let dir = match open_dir(CWD, &self.dir) {
            // Only the directory itself: parents made as root would shut
            // the apps out of their own home.
            Err(Errno::NOENT) if create => {
                match mkdirat(CWD, &self.dir, Mode::RWXU) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(errno) => return Err(errno.into()),
                }
                let root = open_dir(CWD, &self.dir)?;
                self.chown(&root)?;
                root
            }
            result => result?,
        };
        self.walk(dir, self.inner, create)
    }

    /// Walks `dirs` down from `root`, making each missing one when
    /// `create`.
    fn walk(&self, root: OwnedFd, dirs: &[&str], create: bool) -> Result<OwnedFd, Failure> {
        let mut dir = root;
        for name in dirs {
            let created = create
                && match mkdirat(&dir, *name, Mode::RWXU) {
                    Ok(()) => true,
                    Err(Errno::EXIST) => false,
                    Err(errno) => return Err(errno.into()),
                };
            let next = open_dir(&dir, *name)?;
            if created {
                self.chown(&next)?;
            }
            dir = next;
        }
        Ok(dir)
    }

    /// Gives what the guest made to the apps' user.
    fn chown(&self, fd: impl AsFd) -> Result<(), Failure> {
        if let Some(owner) = self.owner {
            fchown(fd, Some(owner.uid), Some(owner.gid))?;
        }
        Ok(())
    }
}

/// The path's segments, or `invalid_path`.
fn segments(path: &str) -> Result<Vec<&str>, Failure> {
    file_path_segments(path).map_err(|invalid| Failure::new("invalid_path", invalid.to_string()))
}

/// A new file under a name nobody had, private to its owner.
fn create_temp(dir: &OwnedFd) -> Result<(String, File), Failure> {
    for _ in 0..TEMP_ATTEMPTS {
        let name = format!(
            "{TEMP_PREFIX}{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        match openat(
            dir,
            name.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(fd) => return Ok((name, File::from(fd))),
            Err(Errno::EXIST) => {}
            Err(errno) => return Err(errno.into()),
        }
    }
    Err(Failure::new("file_failed", "no temporary name was free"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::time::{Duration, Instant};

    use super::*;

    /// A fresh directory with `files` (not yet made) and `outside` in it.
    struct Sandbox {
        base: PathBuf,
    }

    impl Sandbox {
        fn new(name: &str) -> Self {
            let base = std::env::temp_dir().join(format!(
                "hotseat-files-{name}-{}-{}",
                std::process::id(),
                TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(base.join("outside")).expect("outside");
            std::fs::write(base.join("outside/secret"), b"secret").expect("secret");
            Self { base }
        }

        fn root(&self) -> FilesRoot {
            FilesRoot::new(self.files(), None)
        }

        fn files(&self) -> PathBuf {
            self.base.join("files")
        }

        fn outside(&self) -> PathBuf {
            self.base.join("outside")
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    fn code(outcome: &FileOutcome) -> &str {
        match outcome {
            FileOutcome::Err { code, .. } => code,
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    #[test]
    fn a_file_goes_in_and_comes_back_out_through_new_directories() {
        let sandbox = Sandbox::new("round-trip");
        let root = sandbox.root();
        assert_eq!(
            root.put("reports/2026/q1.bin", b"RIFF\0data", false),
            FileOutcome::PutOk { bytes: 9 }
        );
        assert_eq!(
            root.get("reports/2026/q1.bin"),
            FileOutcome::GetOk {
                data: b"RIFF\0data".to_vec()
            }
        );
        for dir in ["", "reports", "reports/2026"] {
            let mode = std::fs::metadata(sandbox.files().join(dir))
                .expect("made")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "{dir:?}");
        }
        let mode = std::fs::metadata(sandbox.files().join("reports/2026/q1.bin"))
            .expect("written")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn writing_again_replaces_the_whole_file_and_leaves_nothing_behind() {
        let sandbox = Sandbox::new("overwrite");
        let root = sandbox.root();
        assert!(matches!(
            root.put("a.txt", &[b'x'; 4096], false),
            FileOutcome::PutOk { .. }
        ));
        assert_eq!(
            root.put("a.txt", b"short", false),
            FileOutcome::PutOk { bytes: 5 }
        );
        assert_eq!(
            root.get("a.txt"),
            FileOutcome::GetOk {
                data: b"short".to_vec()
            }
        );
        let names: Vec<_> = std::fs::read_dir(sandbox.files())
            .expect("listed")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(names, ["a.txt"]);
    }

    #[test]
    fn a_write_that_mustnt_replace_keeps_what_is_there_and_leaves_nothing_behind() {
        let sandbox = Sandbox::new("no-replace");
        let root = sandbox.root();
        assert_eq!(
            root.put("a.txt", b"saved", true),
            FileOutcome::PutOk { bytes: 5 }
        );
        assert_eq!(code(&root.put("a.txt", b"dropped", true)), "file_exists");
        // Nor through a link planted where the file would go.
        symlink(
            sandbox.outside().join("secret"),
            sandbox.files().join("planted"),
        )
        .expect("link");
        assert_eq!(code(&root.put("planted", b"dropped", true)), "file_exists");
        assert_eq!(
            root.get("a.txt"),
            FileOutcome::GetOk {
                data: b"saved".to_vec()
            }
        );
        assert_eq!(
            std::fs::read(sandbox.outside().join("secret")).expect("kept"),
            b"secret"
        );
        let mut names: Vec<_> = std::fs::read_dir(sandbox.files())
            .expect("listed")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["a.txt", "planted"]);
    }

    #[test]
    fn a_path_out_of_the_directory_is_refused() {
        let sandbox = Sandbox::new("traversal");
        let root = sandbox.root();
        for path in [
            "../outside/secret",
            "a/../../outside/secret",
            "/etc/passwd",
            "./a",
            "a//b",
            "a\0b",
            "a\\..\\b",
            "",
        ] {
            assert_eq!(
                code(&root.put(path, b"x", false)),
                "invalid_path",
                "{path:?}"
            );
            assert_eq!(code(&root.get(path)), "invalid_path", "{path:?}");
        }
        assert_eq!(
            std::fs::read(sandbox.outside().join("secret")).expect("kept"),
            b"secret"
        );
    }

    #[test]
    fn no_path_reaches_a_hidden_file_or_folder() {
        let sandbox = Sandbox::new("hidden");
        let root = sandbox.root();
        assert!(matches!(
            root.put("Documents/a.txt", b"x", false),
            FileOutcome::PutOk { .. }
        ));
        std::fs::create_dir_all(sandbox.files().join(".ssh")).expect("ssh");
        std::fs::write(sandbox.files().join(".ssh/id_ed25519"), b"key").expect("key");
        for path in [".bashrc", ".ssh/id_ed25519", "Documents/.env", ".cache/x"] {
            assert_eq!(code(&root.put(path, b"x", false)), "invalid_path", "{path}");
            assert_eq!(code(&root.get(path)), "invalid_path", "{path}");
        }
        assert_eq!(
            std::fs::read(sandbox.files().join(".ssh/id_ed25519")).expect("kept"),
            b"key"
        );
        assert!(!sandbox.files().join(".bashrc").exists());
    }

    #[test]
    fn a_drop_is_staged_out_of_the_home_and_old_drops_are_cleared() {
        let sandbox = Sandbox::new("drops");
        let root = sandbox.root();
        let now = SystemTime::now();
        assert!(matches!(
            root.put("Documents/kept.txt", b"x", false),
            FileOutcome::PutOk { .. }
        ));
        let drops = sandbox.files().join(".cache/hotseat-drops");
        // An hour-old drop stays; one from two days ago, and the oldest past
        // the most kept, go.
        for (index, age) in std::iter::once(2 * 24 * 3600)
            .chain((0..MAX_DROPS as u64 + 4).map(|n| 3600 + n))
            .enumerate()
        {
            let folder = drops.join(format!("old-{index}"));
            std::fs::create_dir_all(&folder).expect("folder");
            std::fs::write(folder.join("a.bin"), b"a").expect("file");
            File::open(&folder)
                .and_then(|dir| dir.set_modified(now - Duration::from_secs(age)))
                .expect("dated");
        }
        assert_eq!(
            root.stage_drop("abab/q1 report.pdf", b"%PDF", now),
            FileOutcome::PutOk { bytes: 4 }
        );
        assert_eq!(
            std::fs::read(drops.join("abab/q1 report.pdf")).expect("staged"),
            b"%PDF"
        );
        assert!(!sandbox.files().join("abab").exists(), "not in the home");
        assert_eq!(code(&root.get("abab/q1 report.pdf")), "file_not_found");
        assert!(!drops.join("old-0").exists(), "past a day");
        assert!(drops.join("old-1").is_dir(), "the newest stay");
        let left = std::fs::read_dir(&drops).expect("listed").count();
        assert_eq!(left, MAX_DROPS + 1, "the most kept, and the new one");
        assert!(sandbox.files().join("Documents/kept.txt").is_file());
        // A staged name is taken once.
        assert_eq!(
            code(&root.stage_drop("abab/q1 report.pdf", b"again", now)),
            "file_exists"
        );
        assert_eq!(
            root.drops().uri_list(&["abab/q1 report.pdf".to_owned()]),
            Some(
                format!(
                    "file://{}/q1%20report.pdf\r\n",
                    drops.join("abab").display()
                )
                .into_bytes()
            )
        );
    }

    #[test]
    fn a_drop_folder_that_is_a_link_is_never_followed() {
        let sandbox = Sandbox::new("drops-link");
        std::fs::create_dir_all(sandbox.files().join(".cache")).expect("cache");
        symlink(
            sandbox.outside(),
            sandbox.files().join(".cache/hotseat-drops"),
        )
        .expect("link");
        let root = sandbox.root();
        assert_eq!(
            code(&root.stage_drop("ab/planted", b"x", SystemTime::now())),
            "invalid_path"
        );
        assert!(!sandbox.outside().join("ab").exists());
        assert!(
            sandbox.outside().join("secret").is_file(),
            "nothing swept there"
        );
    }

    #[test]
    fn a_symbolic_link_on_the_way_is_never_followed() {
        let sandbox = Sandbox::new("symlink-parent");
        let root = sandbox.root();
        assert!(matches!(
            root.put("keep", b"x", false),
            FileOutcome::PutOk { .. }
        ));
        symlink(sandbox.outside(), sandbox.files().join("link")).expect("linked");
        assert_eq!(code(&root.put("link/planted", b"x", false)), "invalid_path");
        assert_eq!(code(&root.get("link/secret")), "invalid_path");
        assert!(!sandbox.outside().join("planted").exists());
    }

    #[test]
    fn a_download_is_checked_as_a_get_would_read_it() {
        let sandbox = Sandbox::new("check");
        let root = sandbox.root();
        assert!(matches!(
            root.put("a/q1.pdf", b"%PDF", false),
            FileOutcome::PutOk { .. }
        ));
        symlink(sandbox.outside().join("secret"), sandbox.files().join("t")).expect("linked");
        assert_eq!(root.check("a/q1.pdf"), Ok(()));
        for refused in ["t", "a", "missing", "../outside/secret", ""] {
            assert!(root.check(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn dropped_files_are_listed_as_file_uris_in_the_directory() {
        let root = FilesRoot::new(PathBuf::from("/home/seat/my files"), None);
        let paths = ["q1 report.pdf", "../escape", "a/ü#?.png", "/etc/passwd"].map(str::to_owned);
        assert_eq!(
            root.uri_list(&paths).as_deref(),
            Some(
                &b"file:///home/seat/my%20files/q1%20report.pdf\r\n\
                   file:///home/seat/my%20files/a/%C3%BC%23%3F.png\r\n"[..]
            )
        );
        assert_eq!(root.uri_list(&paths[1..2]), None);
    }

    #[test]
    fn a_symbolic_link_at_the_file_is_replaced_and_never_read_through() {
        let sandbox = Sandbox::new("symlink-target");
        let root = sandbox.root();
        assert!(matches!(
            root.put("keep", b"x", false),
            FileOutcome::PutOk { .. }
        ));
        let target = sandbox.files().join("t");
        symlink(sandbox.outside().join("secret"), &target).expect("linked");
        assert_eq!(code(&root.get("t")), "invalid_path");
        assert_eq!(
            root.put("t", b"mine", false),
            FileOutcome::PutOk { bytes: 4 }
        );
        assert!(
            std::fs::symlink_metadata(&target)
                .expect("there")
                .file_type()
                .is_file()
        );
        assert_eq!(
            std::fs::read(sandbox.outside().join("secret")).expect("kept"),
            b"secret"
        );
    }

    #[test]
    fn a_directory_that_is_a_symbolic_link_is_refused() {
        let sandbox = Sandbox::new("symlink-root");
        symlink(sandbox.outside(), sandbox.files()).expect("linked");
        let root = sandbox.root();
        assert_eq!(code(&root.get("secret")), "invalid_path");
        assert_eq!(code(&root.put("planted", b"x", false)), "invalid_path");
        assert!(!sandbox.outside().join("planted").exists());
    }

    #[test]
    fn a_fifo_is_refused_without_waiting_for_a_writer() {
        let sandbox = Sandbox::new("fifo");
        let root = sandbox.root();
        assert!(matches!(
            root.put("keep", b"x", false),
            FileOutcome::PutOk { .. }
        ));
        let status = std::process::Command::new("mkfifo")
            .arg(sandbox.files().join("pipe"))
            .status()
            .expect("mkfifo runs");
        assert!(status.success());
        let started = Instant::now();
        assert_eq!(code(&root.get("pipe")), "invalid_path");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_file_too_large_goes_neither_way() {
        let sandbox = Sandbox::new("oversize");
        let root = sandbox.root();
        assert_eq!(
            code(&root.put("big", &vec![0; MAX_FILE_BYTES + 1], false)),
            "payload_too_large"
        );
        assert!(!sandbox.files().join("big").exists());
        assert!(matches!(
            root.put("max", &vec![1; MAX_FILE_BYTES], false),
            FileOutcome::PutOk { .. }
        ));
        let file = File::options()
            .append(true)
            .open(sandbox.files().join("max"))
            .expect("opens");
        file.set_len(MAX_BYTES + 1).expect("grows");
        assert_eq!(code(&root.get("max")), "payload_too_large");
    }

    #[test]
    fn what_isnt_there_or_isnt_a_file_says_so() {
        let sandbox = Sandbox::new("missing");
        let root = sandbox.root();
        assert_eq!(code(&root.get("nothing")), "file_not_found");
        assert!(matches!(
            root.put("dir/file", b"x", false),
            FileOutcome::PutOk { .. }
        ));
        assert_eq!(code(&root.get("dir/nothing")), "file_not_found");
        assert_eq!(code(&root.get("nope/file")), "file_not_found");
        assert_eq!(code(&root.get("dir")), "invalid_path");
        assert_eq!(code(&root.put("dir", b"x", false)), "invalid_path");
        assert_eq!(code(&root.put("dir", b"x", true)), "file_exists");
        assert_eq!(
            code(&root.put("dir/file/below", b"x", false)),
            "invalid_path"
        );
    }

    #[test]
    fn a_file_someone_else_owns_is_not_read_for_the_seat() {
        let sandbox = Sandbox::new("owner");
        assert!(matches!(
            sandbox.root().put("mine", b"x", false),
            FileOutcome::PutOk { .. }
        ));
        let uid = std::fs::metadata(sandbox.files().join("mine"))
            .expect("there")
            .uid();
        let stranger = FilesRoot::new(
            sandbox.files(),
            Some(SeatUser {
                uid: uid.wrapping_add(1),
                gid: 0,
            }),
        );
        assert_eq!(code(&stranger.get("mine")), "permission_denied");
    }
}
