//! The desktop's icons: what is in `Desktop` in the apps' home, and the
//! changes made to it from the desktop itself.
//!
//! The guest runs as root while the apps' user owns the folder, so, as
//! with [`crate::files`], anything in it may be a trap. The folder is
//! opened refusing a symbolic link in its place, and every name in it is
//! one plain segment reached from that descriptor with `*at` calls that
//! never follow a link: deleting, renaming and writing act on a link
//! itself, never on what it points at. A shortcut is read only from a
//! regular file the apps' user owns, and a link is shown only when it
//! resolves inside the folder, as what it points at.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, fchown};
use std::path::{Path, PathBuf};

use hotseat_proto::{FileOutcome, MAX_FILE_SEGMENT_LEN, file_path_segments};
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, RenameFlags, fchmod, fstat, mkdirat, openat,
    readlinkat, renameat_with, statat, symlinkat, unlinkat,
};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::apps::{self, AppEntry};
use crate::files::{self, FilesRoot};
use crate::files_app::{Kind, MAX_NAME_ATTEMPTS, Properties, UNTITLED, label, nth_name};
use crate::init::SeatUser;
use crate::shell_ipc;
use crate::trash::{self, MAX_DEPTH, children, remove_at};
use crate::ui::icons::Glyph;

/// The most icons shown: a folder with more shows its first ones, so a
/// huge folder never stalls the desktop.
pub const MAX_DESKTOP_ENTRIES: usize = 256;
/// The most names looked at for them, hidden ones included.
const MAX_SCANNED: usize = 4 * MAX_DESKTOP_ENTRIES;
/// The folder under the apps' home, as the Files app's Desktop place.
const DESKTOP_DIR: &str = "Desktop";
/// What a new folder is called, numbered when taken.
const NEW_FOLDER: &str = "New folder";
/// A shortcut's extension.
const SHORTCUT: &str = ".desktop";
/// The Trash's icon's name: never a file's, so no file can take its place.
pub const TRASH_ITEM_NAME: &str = "\0trash";
/// Where the icons' places are kept in the person's settings folder, and
/// the longest such file read: room for every icon's place many times.
const LAYOUT_FILE: &str = "desktop.json";
const MAX_LAYOUT_BYTES: usize = 256 * 1024;
/// The most apps pinned to the taskbar: more are refused.
pub const MAX_PINNED_APPS: usize = 16;

/// The most bytes one paste copies, all its files together: past it the
/// copy that would cross it fails, so a huge folder can't fill the disk.
const MAX_COPY_BYTES: u64 = 512 * 1024 * 1024;

/// The most files, folders and links one paste copies, all together.
const MAX_COPY_ENTRIES: usize = 10_000;
/// Folders and files made here, as the apps' user would make them.
const FOLDER_MODE: Mode = Mode::from_raw_mode(0o755);
const FILE_MODE: Mode = Mode::from_raw_mode(0o644);

/// What an icon on the desktop is.
#[derive(Debug, Clone, PartialEq)]
pub enum DesktopKind {
    /// A folder.
    Folder,
    /// An app's desktop entry, which starts it.
    Shortcut(Box<AppEntry>),
    /// Any other file, drawn with its kind's glyph.
    File(Glyph),
    /// The Trash, first on the desktop and in no folder.
    Trash {
        /// Whether anything is in it.
        full: bool,
    },
}

/// One icon on the desktop.
#[derive(Debug, Clone, PartialEq)]
pub struct DesktopItem {
    /// Its file name in the folder.
    pub name: String,
    pub kind: DesktopKind,
    /// When it last changed, in seconds since the epoch, and its size in
    /// bytes, as `Sort by` orders icons.
    pub modified: i64,
    pub size: u64,
    /// Whether it is a link, shown as the folder or file it points at.
    pub link: bool,
}

impl DesktopItem {
    /// The icon of `name`, a `kind`, with no time or size known.
    #[must_use]
    pub fn new(name: &str, kind: DesktopKind) -> Self {
        Self {
            name: name.to_owned(),
            kind,
            modified: 0,
            size: 0,
            link: false,
        }
    }

    /// The Trash's icon, `full` or not.
    #[must_use]
    pub fn trash(full: bool) -> Self {
        Self::new(TRASH_ITEM_NAME, DesktopKind::Trash { full })
    }

    /// What its icon says: a shortcut's app name, the Trash's, or the
    /// file name.
    #[must_use]
    pub fn label(&self) -> &str {
        match &self.kind {
            DesktopKind::Shortcut(app) => &app.name,
            DesktopKind::Trash { .. } => "Trash",
            DesktopKind::Folder | DesktopKind::File(_) => &self.name,
        }
    }

    #[must_use]
    pub const fn is_folder(&self) -> bool {
        matches!(self.kind, DesktopKind::Folder)
    }

    #[must_use]
    pub const fn is_trash(&self) -> bool {
        matches!(self.kind, DesktopKind::Trash { .. })
    }
}

/// Where the icons sit on the desktop's grid, by file name: each its
/// `[column, row]`; and the apps pinned to the taskbar, as kept in
/// `~/.config/hotseat/desktop.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopLayout {
    pub slots: BTreeMap<String, [u16; 2]>,
    /// The apps pinned to the taskbar, by their desktop file ids, in the
    /// taskbar's order: each once, at most [`MAX_PINNED_APPS`].
    #[serde(default)]
    pub pinned_apps: Vec<String>,
}

/// When the folder or any `.desktop` entry in it last changed, to tell that
/// it did without listing and re-parsing everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    modified: (i128, i128),
    inode: u64,
    device: i128,
    shortcuts: u64,
}

/// What a paste onto the desktop made, and what failed.
#[derive(Debug, Default)]
pub struct Pasted {
    /// The names it made, in the order pasted.
    pub made: Vec<String>,
    /// What couldn't be pasted, by name, and why.
    pub failed: Vec<(String, io::Error)>,
}

/// The desktop's folder, and who owns what is made in it.
#[derive(Debug, Clone)]
pub struct DesktopDir {
    /// The apps' home, which holds the folder and the Trash.
    home: PathBuf,
    dir: PathBuf,
    owner: Option<SeatUser>,
    /// Where shortcuts' icons are looked up ([`apps::default_icon_dirs`]).
    icon_dirs: Vec<PathBuf>,
    /// The Seat's browser, which a shortcut to it starts with its flags.
    browser: OsString,
}

impl DesktopDir {
    /// `Desktop` in `home`, with what is made in it owned by `owner` when
    /// the guest makes it as root; shortcuts find their icons in
    /// `icon_dirs`, and know `browser` for the Seat's.
    #[must_use]
    pub fn new(
        home: &Path,
        owner: Option<SeatUser>,
        icon_dirs: Vec<PathBuf>,
        browser: OsString,
    ) -> Self {
        Self {
            home: home.to_path_buf(),
            dir: home.join(DESKTOP_DIR),
            owner,
            icon_dirs,
            browser,
        }
    }

    /// The folder.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.dir
    }

    /// When the folder or any `.desktop` entry in `items` last changed;
    /// `None` while the folder doesn't exist or isn't a real directory.
    #[must_use]
    pub fn stamp(&self, items: &[DesktopItem]) -> Option<Stamp> {
        let dir = open_dir(CWD, &self.dir).ok()?;
        let dir_stat = fstat(&dir).ok()?;
        let mut shortcuts = FNV_OFFSET;
        for item in items {
            if !item.name.ends_with(SHORTCUT) {
                continue;
            }
            mix_bytes(&mut shortcuts, item.name.as_bytes());
            if let Ok(name) = plain_name(&item.name)
                && let Ok(stat) = statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)
            {
                mix_stat(&mut shortcuts, &stat);
            } else {
                mix_bytes(&mut shortcuts, &[0xff]);
            }
        }
        Some(make_stamp(&dir_stat, shortcuts))
    }

    /// The icons: folders first, then the rest by what they say, ignoring
    /// case, ties by file name. Hidden files, special files, names that
    /// aren't UTF-8 and links out of the folder are left out.
    #[must_use]
    pub fn scan(&self) -> Vec<DesktopItem> {
        self.scan_with_stamp().0
    }

    /// Like [`DesktopDir::scan`], also capturing the [`Stamp`] from the same
    /// `O_NOFOLLOW` directory descriptor *before* reading entries and from
    /// each opened `.desktop` descriptor as it is read, closing TOCTOU gaps.
    #[must_use]
    pub fn scan_with_stamp(&self) -> (Vec<DesktopItem>, Option<Stamp>) {
        let Ok(dir) = open_dir(CWD, &self.dir) else {
            return (Vec::new(), None);
        };
        let Ok(dir_stat) = fstat(&dir) else {
            return (Vec::new(), None);
        };
        let Ok(entries) = Dir::read_from(&dir) else {
            return (Vec::new(), Some(make_stamp(&dir_stat, FNV_OFFSET)));
        };
        let mut items = Vec::new();
        let mut shortcut_stats: Vec<(String, Option<rustix::fs::Stat>)> = Vec::new();
        for entry in entries.take(MAX_SCANNED) {
            if items.len() == MAX_DESKTOP_ENTRIES {
                break;
            }
            let Ok(entry) = entry else {
                continue;
            };
            // Hidden names, `.` and `..` among them, and control characters
            // aren't shown (matching `plain_name` so every icon can be acted on).
            let Some(name) = entry
                .file_name()
                .to_str()
                .ok()
                .filter(|name| !name.starts_with('.') && !name.chars().any(char::is_control))
            else {
                continue;
            };
            if let Some((kind, stat)) = self.kind_of(&dir, entry.file_name(), name) {
                if name.ends_with(SHORTCUT) {
                    shortcut_stats.push((name.to_owned(), stat));
                }
                // A link's own `lstat` is what is kept of it.
                let link = stat
                    .is_some_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Symlink);
                items.push(DesktopItem {
                    modified: stat.map_or(0, |stat| stat.st_mtime),
                    size: stat.map_or(0, |stat| u64::try_from(stat.st_size).unwrap_or(0)),
                    link,
                    ..DesktopItem::new(name, kind)
                });
            }
        }
        items.sort_by_cached_key(|item| {
            (
                !item.is_folder(),
                item.label().to_lowercase(),
                item.name.clone(),
            )
        });
        let mut shortcuts = FNV_OFFSET;
        for item in &items {
            if !item.name.ends_with(SHORTCUT) {
                continue;
            }
            mix_bytes(&mut shortcuts, item.name.as_bytes());
            if let Some((_, Some(stat))) =
                shortcut_stats.iter().find(|(name, _)| name == &item.name)
            {
                mix_stat(&mut shortcuts, stat);
            } else {
                mix_bytes(&mut shortcuts, &[0xff]);
            }
        }
        let stamp = make_stamp(&dir_stat, shortcuts);
        (items, Some(stamp))
    }

    fn kind_of(
        &self,
        dir: &OwnedFd,
        raw: &CStr,
        name: &str,
    ) -> Option<(DesktopKind, Option<rustix::fs::Stat>)> {
        let stat = statat(dir, raw, AtFlags::SYMLINK_NOFOLLOW).ok()?;
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => Some((DesktopKind::Folder, Some(stat))),
            FileType::RegularFile => {
                let (app, file_stat) = self.shortcut(dir, name);
                let kind = app.map_or_else(
                    || file_kind(name),
                    |app| DesktopKind::Shortcut(Box::new(app)),
                );
                Some((kind, file_stat.or(Some(stat))))
            }
            FileType::Symlink => self.linked(dir, name).map(|kind| (kind, Some(stat))),
            _ => None,
        }
    }

    /// The app the shortcut `name` in `dir` starts, and the `fstat` of
    /// the file read ([`apps::read_shortcut`]).
    fn shortcut(&self, dir: &OwnedFd, name: &str) -> (Option<AppEntry>, Option<rustix::fs::Stat>) {
        if !name.ends_with(SHORTCUT) {
            return (None, None);
        }
        apps::read_shortcut(
            dir,
            Path::new(name),
            &self.icon_dirs,
            &self.browser,
            self.owner.map(|owner| owner.uid),
        )
    }

    /// The app the shortcut at the absolute `path` starts, read as the
    /// desktop reads its own ([`apps::read_shortcut`]): what opening it
    /// from Files launches. Only a path in the apps' home is read, walked
    /// from the home one plain segment at a time through folders the apps'
    /// user owns, never through a link, so a link swapped in for a folder
    /// can't point the root guest at a file elsewhere.
    #[must_use]
    pub fn shortcut_at(&self, path: &Path) -> Option<AppEntry> {
        let name = path.file_name()?;
        let dir = self.home_dir_at(path.parent()?, true).ok()?;
        apps::read_shortcut(
            &dir,
            Path::new(name),
            &self.icon_dirs,
            &self.browser,
            self.owner.map(|owner| owner.uid),
        )
        .0
    }

    /// Opens the folder at `path`, the apps' home or a real folder in it, as
    /// a terminal is opened in: walked from the home one plain segment at a
    /// time, never through a link, so a link swapped in for a folder can't
    /// point the root guest elsewhere.
    ///
    /// # Errors
    ///
    /// `PermissionDenied` for a path out of the home, `InvalidInput` for
    /// one that isn't plain, or why a folder on the way couldn't be opened:
    /// a link or a file in its place among them.
    pub fn home_folder(&self, path: &Path) -> io::Result<OwnedFd> {
        self.home_dir_at(path, false)
    }

    /// Opens the folder at `path` in the apps' home, or the home itself,
    /// one plain segment at a time from the home and never through a link;
    /// with `owned`, only through folders the apps' user owns (or anyone,
    /// when the guest isn't root).
    fn home_dir_at(&self, path: &Path, owned: bool) -> io::Result<OwnedFd> {
        files::open_home_folder(&self.home, path, |dir| {
            if owned
                && let Some(owner) = self.owner
                && fstat(dir)?.st_uid != owner.uid
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        })
    }

    /// What the Properties card shows of the icon `name`, read from the
    /// folder without following it when it is a link.
    ///
    /// # Errors
    ///
    /// `InvalidInput` for a name that isn't one plain segment, or why it
    /// couldn't be read.
    pub fn properties(&self, name: &str) -> io::Result<Properties> {
        let name = plain_name(name)?;
        Properties::read(self.open(false)?, OsStr::new(name), &self.dir)
    }

    /// Where the icons sat when last arranged, and the apps pinned to the
    /// taskbar, each once and the first [`MAX_PINNED_APPS`] of them, from
    /// the person's settings folder; none when there is no valid file of
    /// them.
    #[must_use]
    pub fn load_layout(&self) -> DesktopLayout {
        let mut layout: DesktopLayout =
            shell_ipc::load_config(&self.home, self.owner, LAYOUT_FILE, MAX_LAYOUT_BYTES)
                .unwrap_or_default();
        let mut seen = std::collections::HashSet::new();
        layout.pinned_apps.retain(|id| seen.insert(id.clone()));
        layout.pinned_apps.truncate(MAX_PINNED_APPS);
        layout
    }

    /// Keeps where the icons sit for the next boot, in the person's
    /// settings folder ([`shell_ipc::save_config`]).
    ///
    /// # Errors
    ///
    /// When the folder or file can't be written.
    pub fn save_layout(&self, layout: &DesktopLayout) -> io::Result<()> {
        shell_ipc::save_config(&self.home, self.owner, LAYOUT_FILE, layout)
    }

    /// What the link `name` points at, when it is a folder or a regular
    /// file in the folder; never a shortcut. Verifies `self.dir` still names
    /// the same inode as the `O_NOFOLLOW`-opened `dir` descriptor first.
    fn linked(&self, dir: &OwnedFd, name: &str) -> Option<DesktopKind> {
        let dir_stat = fstat(dir).ok()?;
        let path_meta = std::fs::symlink_metadata(&self.dir).ok()?;
        if !path_meta.is_dir()
            || path_meta.ino() != dir_stat.st_ino
            || i128::from(path_meta.dev()) != i128::from(dir_stat.st_dev)
        {
            return None;
        }
        let root = std::fs::canonicalize(&self.dir).ok()?;
        let target = std::fs::canonicalize(self.dir.join(name)).ok()?;
        if target == root || !target.starts_with(&root) {
            return None;
        }
        let metadata = std::fs::metadata(&target).ok()?;
        if metadata.is_dir() {
            Some(DesktopKind::Folder)
        } else if metadata.is_file() {
            Some(file_kind(name))
        } else {
            None
        }
    }

    /// Creates the desktop folder if it doesn't exist yet, owned by the
    /// Seat's user and refusing a symlink in its place.
    ///
    /// # Errors
    ///
    /// When the folder can't be created or opened safely.
    pub fn ensure_dir(&self) -> io::Result<()> {
        self.open(true).map(drop)
    }

    /// Makes a folder, "New folder" or the first free "New folder 2",
    /// "New folder 3"...; returns its name. The desktop's folder is made
    /// if it isn't there.
    ///
    /// # Errors
    ///
    /// When it can't be made.
    pub fn create_folder(&self) -> io::Result<String> {
        let dir = self.open(true)?;
        claim(NEW_FOLDER, true, |name| {
            mkdirat(&dir, name, FOLDER_MODE)?;
            self.chown(open_dir(&dir, name)?)
        })
    }

    /// Makes an empty text file, "Untitled.txt" or the first free
    /// "Untitled 2.txt", "Untitled 3.txt"...; returns its name. The
    /// desktop's folder is made if it isn't there.
    ///
    /// # Errors
    ///
    /// When it can't be made.
    pub fn create_text_file(&self) -> io::Result<String> {
        let dir = self.open(true)?;
        claim(UNTITLED, false, |name| self.write_new(&dir, name, &[]))
    }

    /// Saves the PNG `png` as `stem.png`, or the first free
    /// `stem 2.png`, `stem 3.png`...; returns its name. The desktop's
    /// folder is made if it isn't there.
    ///
    /// # Errors
    ///
    /// When it can't be saved.
    pub fn save_png(&self, stem: &str, png: &[u8]) -> io::Result<String> {
        let stem = plain_name(stem)?;
        let filename = format!("{stem}.png");
        let _ = plain_name(&filename)?;
        let dir = self.open(true)?;
        claim(&filename, false, |name| self.write_new(&dir, name, png))
    }

    /// Renames `from` to `to`, both plain names in the folder, never
    /// replacing what is called `to`.
    ///
    /// # Errors
    ///
    /// `InvalidInput` for a name that isn't one plain segment,
    /// `AlreadyExists` when `to` is taken, or why it failed.
    pub fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let (from, to) = (plain_name(from)?, plain_name(to)?);
        let dir = self.open(false)?;
        Ok(renameat_with(&dir, from, &dir, to, RenameFlags::NOREPLACE)?)
    }

    /// Deletes `name` for good: a folder with all it holds, anything else,
    /// links included, alone.
    ///
    /// # Errors
    ///
    /// `InvalidInput` for a name that isn't one plain segment, or why it
    /// failed.
    pub fn delete(&self, name: &str) -> io::Result<()> {
        let name = CString::new(plain_name(name)?)?;
        let dir = self.open(false)?;
        remove_at(&dir, &name, 0)
    }

    /// Moves `name` to the Trash ([`trash::move_to_trash`]).
    ///
    /// # Errors
    ///
    /// `InvalidInput` for a name that isn't one plain segment, or why it
    /// couldn't be moved.
    pub fn trash(&self, name: &str) -> io::Result<()> {
        let path = self.dir.join(plain_name(name)?);
        trash::move_to_trash(&self.home, &path).map(drop)
    }

    /// Moves the icons `names` into the desktop's folder `folder`, each
    /// under its own name or the first free numbered one: renamed within
    /// the Seat user's files, so who owns them stays, never through a link
    /// and never the folder into itself. Returns how many moved; the
    /// Trash's icon and names that aren't plain are skipped.
    ///
    /// # Errors
    ///
    /// When the desktop or `folder` can't be opened.
    pub fn move_into_folder(&self, names: &[String], folder: &str) -> io::Result<usize> {
        let folder = plain_name(folder)?;
        let desktop = self.open(false)?;
        let target = open_dir(&desktop, folder)?;
        let mut moved = 0;
        for name in names {
            let Ok(name) = plain_name(name) else {
                continue;
            };
            if name == folder {
                continue;
            }
            let is_folder = statat(&desktop, name, AtFlags::SYMLINK_NOFOLLOW)
                .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Directory);
            let renamed = claim(name, is_folder, |candidate| {
                Ok(renameat_with(
                    &desktop,
                    name,
                    &target,
                    candidate,
                    RenameFlags::NOREPLACE,
                )?)
            });
            match renamed {
                Ok(_) => moved += 1,
                Err(error) => tracing::warn!(%error, "couldn't move an icon into a folder"),
            }
        }
        Ok(moved)
    }

    /// Whether anything is in the Trash.
    #[must_use]
    pub fn trash_full(&self) -> bool {
        !trash::is_empty(&self.home)
    }

    /// Deletes everything in the Trash for good.
    ///
    /// # Errors
    ///
    /// Why something couldn't be deleted.
    pub fn empty_trash(&self) -> io::Result<()> {
        trash::empty_trash(&self.home)
    }

    /// Puts a shortcut that starts `app` on the desktop, named after its
    /// id; returns its file name.
    ///
    /// # Errors
    ///
    /// `InvalidInput` when its command isn't UTF-8, or why it couldn't be
    /// written.
    pub fn add_app_shortcut(&self, app: &AppEntry) -> io::Result<String> {
        let text = shortcut_text(app)?;
        let id: String = app
            .id
            .chars()
            .map(|c| if c == '/' || c.is_control() { '-' } else { c })
            .collect();
        let id = id.trim_start_matches('.');
        let max_id = MAX_FILE_SEGMENT_LEN.saturating_sub(SHORTCUT.len() + 16);
        let id = truncate_utf8(id, max_id);
        let id = if id.is_empty() { "app" } else { id };
        let dir = self.open(true)?;
        claim(&format!("{id}{SHORTCUT}"), false, |name| {
            self.write_new(&dir, name, text.as_bytes())
        })
    }

    /// Copies the files at `paths` in `files` onto the desktop, or into its
    /// folder `folder`, each under its own name or the first free numbered
    /// one; returns how many were copied. Paths out of `files`, and what
    /// isn't a regular file there, are skipped.
    ///
    /// # Errors
    ///
    /// When the desktop or `folder` can't be opened, or why the first file
    /// that couldn't be written failed, once the rest are copied.
    pub fn receive_dropped_files(
        &self,
        files: &FilesRoot,
        paths: &[String],
        folder: Option<&str>,
    ) -> io::Result<usize> {
        let desktop = self.open(true)?;
        let target = match folder {
            Some(folder) => open_dir(&desktop, plain_name(folder)?)?,
            None => desktop,
        };
        let mut copied = 0;
        let mut failed = None;
        for path in paths {
            let Some(name) = file_path_segments(path)
                .ok()
                .and_then(|segments| segments.last().copied())
            else {
                continue;
            };
            let FileOutcome::GetOk { data } = files.get(path) else {
                continue;
            };
            match claim(name, false, |name| self.write_new(&target, name, &data)) {
                Ok(_) => copied += 1,
                Err(error) => {
                    failed.get_or_insert(error);
                }
            }
        }
        failed.map_or(Ok(copied), Err)
    }

    /// Puts the files and folders at `paths`, in the apps' home, onto the
    /// desktop, or into its folder `folder`: moved when `cut`, else copied,
    /// each under its own name or the first free numbered one. Each is
    /// reached from the home one plain segment at a time through folders
    /// the apps' user owns, never through a link, and only what that user
    /// owns is moved or copied; a copy is theirs, links copied as links.
    /// What is cut from where it goes stays as it is, named among those
    /// made. Returns the names made, and what failed by name.
    #[must_use]
    pub fn paste(&self, paths: &[PathBuf], cut: bool, folder: Option<&str>) -> Pasted {
        let mut pasted = Pasted::default();
        let target = self.open(true).and_then(|desktop| match folder {
            Some(folder) => Ok(open_dir(&desktop, plain_name(folder)?)?),
            None => Ok(desktop),
        });
        let target = match target {
            Ok(target) => target,
            Err(error) => {
                pasted.failed.push((DESKTOP_DIR.to_owned(), error));
                return pasted;
            }
        };
        let target_path = folder.map_or_else(|| self.dir.clone(), |folder| self.dir.join(folder));
        let mut budget = CopyBudget::new();
        for path in paths {
            match self.paste_one(path, (&target, &target_path), cut, &mut budget) {
                Ok(name) => pasted.made.push(name),
                Err(error) => pasted.failed.push((label(path), error)),
            }
        }
        pasted
    }

    /// Moves, when `cut`, or copies the file or folder at `path` into
    /// `target`, the folder at `target_path`, as [`DesktopDir::paste`]
    /// does, a copy taken from `budget`; returns the name it took, its
    /// own when cut from there.
    fn paste_one(
        &self,
        path: &Path,
        (target, target_path): (&OwnedFd, &Path),
        cut: bool,
        budget: &mut CopyBudget,
    ) -> io::Result<String> {
        if target_path.starts_with(path) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "can't put a folder into itself",
            ));
        }
        let (from, name, stat) = self.owned_item(path)?;
        if cut && path.parent() == Some(target_path) {
            return Ok(name.to_owned());
        }
        let folder = FileType::from_raw_mode(stat.st_mode) == FileType::Directory;
        claim(name, folder, |candidate| {
            if cut {
                Ok(renameat_with(
                    &from,
                    name,
                    target,
                    candidate,
                    RenameFlags::NOREPLACE,
                )?)
            } else {
                self.copy_at(
                    (&from, OsStr::new(name)),
                    (target, OsStr::new(candidate)),
                    0,
                    budget,
                )
            }
        })
    }

    /// Opens the folder holding `path`, in the apps' home, and checks
    /// what is there is the apps' user's, never through a link: the
    /// folder, its plain name in it and what it is.
    fn owned_item<'a>(&self, path: &'a Path) -> io::Result<(OwnedFd, &'a str, rustix::fs::Stat)> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let name = plain_name(name.to_str().ok_or(io::ErrorKind::InvalidInput)?)?;
        let folder = self.home_dir_at(parent, true)?;
        let stat = statat(&folder, name, AtFlags::SYMLINK_NOFOLLOW)?;
        self.check_owner(&stat)?;
        Ok((folder, name, stat))
    }

    /// Copies `name` in `from` to the new `copy` in `to`, `depth` folders
    /// down: a folder with all it holds, a regular file with its
    /// permissions, a link as a link, each the apps' user's and given to
    /// them, never followed, each taken from `budget`. Anything else,
    /// anyone else's, or past the budget fails the copy, and what it made
    /// goes.
    fn copy_at(
        &self,
        (from, name): (&OwnedFd, &OsStr),
        (to, copy): (&OwnedFd, &OsStr),
        depth: usize,
        budget: &mut CopyBudget,
    ) -> io::Result<()> {
        let stat = statat(from, name, AtFlags::SYMLINK_NOFOLLOW)?;
        self.check_owner(&stat)?;
        let permissions = Mode::from_raw_mode(stat.st_mode & 0o777);
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => {
                if depth == MAX_DEPTH {
                    return Err(io::Error::other("the folder is nested too deeply"));
                }
                // The guest's alone while it fills: only once all it holds
                // is copied does it take its permissions and go to the
                // apps' user, so they can't swap anything into it midway.
                mkdirat(to, copy, Mode::RWXU)?;
                let made = match open_dir(to, copy) {
                    Ok(made) => made,
                    Err(errno) => {
                        let _ = unlinkat(to, copy, AtFlags::REMOVEDIR);
                        return Err(errno.into());
                    }
                };
                let copied = (|| {
                    budget.take(0)?;
                    // Checked again as opened: the name may name another
                    // folder by now.
                    let source = open_dir(from, name)?;
                    self.check_owner(&fstat(&source)?)?;
                    for child in budget.children(&source)? {
                        let child = OsStr::from_bytes(child.as_bytes());
                        self.copy_at((&source, child), (&made, child), depth + 1, budget)?;
                    }
                    fchmod(&made, permissions)?;
                    self.chown(&made)
                })();
                if copied.is_err() {
                    // Emptied through the folder opened, never by its name.
                    if let Ok(made_children) = children(&made) {
                        for child in made_children {
                            let _ = remove_at(&made, &child, depth + 1);
                        }
                    }
                    let _ = unlinkat(to, copy, AtFlags::REMOVEDIR);
                }
                copied
            }
            FileType::RegularFile => {
                // Without `NONBLOCK`, opening a FIFO swapped in waits.
                let source = openat(
                    from,
                    name,
                    OFlags::RDONLY
                        | OFlags::NOFOLLOW
                        | OFlags::NONBLOCK
                        | OFlags::NOCTTY
                        | OFlags::CLOEXEC,
                    Mode::empty(),
                )?;
                let opened = fstat(&source)?;
                if FileType::from_raw_mode(opened.st_mode) != FileType::RegularFile {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                self.check_owner(&opened)?;
                let made = openat(
                    to,
                    copy,
                    OFlags::WRONLY
                        | OFlags::CREATE
                        | OFlags::EXCL
                        | OFlags::NOFOLLOW
                        | OFlags::CLOEXEC,
                    permissions,
                )?;
                let mut made = File::from(made);
                // No more than it held when opened, so a file still being
                // written to can't make the copy endless.
                let size = u64::try_from(opened.st_size).unwrap_or(0);
                let copied = budget
                    .take(size)
                    .and_then(|()| io::copy(&mut File::from(source).take(size), &mut made))
                    .map(drop)
                    .and_then(|()| Ok(fchmod(&made, permissions)?))
                    .and_then(|()| self.chown(&made));
                if copied.is_err() {
                    let _ = unlinkat(to, copy, AtFlags::empty());
                }
                copied
            }
            FileType::Symlink => {
                let link = readlinkat(from, name, Vec::new())?;
                symlinkat(link.as_c_str(), to, copy)?;
                if let Err(error) = budget.take(0) {
                    let _ = unlinkat(to, copy, AtFlags::empty());
                    return Err(error);
                }
                match self.owner {
                    Some(owner) => give_link(to, copy, owner),
                    None => Ok(()),
                }
            }
            _ => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "can't copy a special file",
            )),
        }
    }

    /// Whether what `stat` describes is the apps' user's, or anyone's when
    /// the guest isn't root: `PermissionDenied` when it isn't.
    fn check_owner(&self, stat: &rustix::fs::Stat) -> io::Result<()> {
        match self.owner {
            Some(owner) if stat.st_uid != owner.uid => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "it isn't the Seat user's",
            )),
            _ => Ok(()),
        }
    }

    /// Moves the files and folders at `paths`, in the apps' home and the
    /// apps' user's, to the Trash ([`trash::move_to_trash`]); returns what
    /// failed by name.
    #[must_use]
    pub fn trash_paths(&self, paths: &[PathBuf]) -> Vec<(String, io::Error)> {
        paths
            .iter()
            .filter_map(|path| {
                let error = self
                    .owned_item(path)
                    .and_then(|_| trash::move_to_trash(&self.home, path).map(drop))
                    .err()?;
                Some((label(path), error))
            })
            .collect()
    }

    /// Opens the folder, making it when `create` and it isn't there. It
    /// is never followed if it is a symbolic link.
    fn open(&self, create: bool) -> io::Result<OwnedFd> {
        match open_dir(CWD, &self.dir) {
            Err(Errno::NOENT) if create => {
                match mkdirat(CWD, &self.dir, FOLDER_MODE) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(errno) => return Err(errno.into()),
                }
                let dir = open_dir(CWD, &self.dir)?;
                self.chown(&dir)?;
                Ok(dir)
            }
            result => Ok(result?),
        }
    }

    /// Writes `data` to the new file `name` in `dir`: never over anything,
    /// a link included, and nothing left behind on failure.
    fn write_new(&self, dir: &OwnedFd, name: &str, data: &[u8]) -> io::Result<()> {
        let fd = openat(
            dir,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            FILE_MODE,
        )?;
        let mut file = File::from(fd);
        let written = file.write_all(data).and_then(|()| self.chown(&file));
        if written.is_err() {
            let _ = unlinkat(dir, name, AtFlags::empty());
        }
        written
    }

    /// Gives what the guest made to the apps' user.
    fn chown(&self, fd: impl AsFd) -> io::Result<()> {
        if let Some(owner) = self.owner {
            fchown(fd, Some(owner.uid), Some(owner.gid))?;
        }
        Ok(())
    }
}

/// What one paste may still copy: past [`MAX_COPY_BYTES`] or
/// [`MAX_COPY_ENTRIES`], all it copies together, a copy fails.
struct CopyBudget {
    bytes: u64,
    entries: usize,
}

impl CopyBudget {
    fn new() -> Self {
        Self {
            bytes: MAX_COPY_BYTES,
            entries: MAX_COPY_ENTRIES,
        }
    }

    /// Takes one entry of `bytes` bytes, or fails, taking nothing, when
    /// the paste would copy too much.
    fn take(&mut self, bytes: u64) -> io::Result<()> {
        let Some(entries) = self.entries.checked_sub(1) else {
            return Err(too_much(&format!("{MAX_COPY_ENTRIES} items")));
        };
        let Some(left) = self.bytes.checked_sub(bytes) else {
            return Err(too_much(&format!("{} MiB", MAX_COPY_BYTES >> 20)));
        };
        self.entries = entries;
        self.bytes = left;
        Ok(())
    }

    /// The names in the folder `dir`, read one at a time: as soon as there
    /// are more than the entries left, which each would take, it fails as
    /// [`CopyBudget::take`] would, taking nothing and never reading the
    /// rest, so a folder of millions is never listed whole.
    fn children(&self, dir: &OwnedFd) -> io::Result<Vec<CString>> {
        let mut names = Vec::new();
        for entry in Dir::read_from(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            if names.len() == self.entries {
                return Err(too_much(&format!("{MAX_COPY_ENTRIES} items")));
            }
            names.push(name.to_owned());
        }
        Ok(names)
    }
}

/// Why a paste copying more than `what` fails.
fn too_much(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::QuotaExceeded,
        format!("can't copy more than {what} at once"),
    )
}

/// Opens the directory `path` names in `dir`, refusing a symbolic link.
fn open_dir(dir: impl AsFd, path: impl rustix::path::Arg) -> Result<OwnedFd, Errno> {
    openat(
        dir,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// Gives the link `name` in `dir`, just made, to `owner`, through a
/// descriptor of the link itself: by name, the apps' user could swap in a
/// hard link to a file of root's first and be given that file. Anything
/// but a link there now is refused, and left as it is; a link that can't
/// be given goes, so none of root's is left behind.
#[cfg(target_os = "linux")]
fn give_link(dir: &OwnedFd, name: &OsStr, owner: SeatUser) -> io::Result<()> {
    let link = openat(
        dir,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    if FileType::from_raw_mode(fstat(&link)?.st_mode) != FileType::Symlink {
        return Err(io::Error::other("the copied link was replaced"));
    }
    let given = rustix::fs::chownat(
        &link,
        "",
        Some(rustix::fs::Uid::from_raw(owner.uid)),
        Some(rustix::fs::Gid::from_raw(owner.gid)),
        AtFlags::EMPTY_PATH,
    );
    if given.is_err() {
        let _ = unlinkat(dir, name, AtFlags::empty());
    }
    Ok(given?)
}

/// Elsewhere a link can't be given away safely, so it goes; the guest
/// runs as root only on Linux.
#[cfg(not(target_os = "linux"))]
fn give_link(dir: &OwnedFd, name: &OsStr, _owner: SeatUser) -> io::Result<()> {
    let _ = unlinkat(dir, name, AtFlags::empty());
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "a link can be given away only on Linux",
    ))
}

/// A file's icon by its name's extension, as the Files app shows it.
fn file_kind(name: &str) -> DesktopKind {
    DesktopKind::File(Kind::of(OsStr::new(name)).glyph())
}

/// `name` when it is one plain segment a file can be called: not empty,
/// `.` or `..`, with no `/` or control character, and short enough.
fn plain_name(name: &str) -> io::Result<&str> {
    let plain = !matches!(name, "" | "." | "..")
        && name.len() <= MAX_FILE_SEGMENT_LEN
        && !name.contains('/')
        && !name.chars().any(char::is_control);
    if plain {
        Ok(name)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a plain file name",
        ))
    }
}

/// Runs `create` on the first free name for `name`, numbered as the Files
/// app numbers copies: `create` fails with `AlreadyExists` on a taken
/// name, so nothing is ever overwritten. Returns the name it made.
fn claim(
    name: &str,
    folder: bool,
    mut create: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<String> {
    for n in 1..=MAX_NAME_ATTEMPTS {
        let candidate = nth_name(OsStr::new(name), n, folder)
            .into_string()
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        match create(&candidate) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            made => return made.map(|()| candidate),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// A desktop entry that starts `app`, as the [Desktop Entry
/// Specification] writes one.
///
/// [Desktop Entry Specification]: https://specifications.freedesktop.org/desktop-entry-spec/latest/
fn shortcut_text(app: &AppEntry) -> io::Result<String> {
    let text = |value: &OsString| {
        value
            .to_str()
            .map(exec_arg)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not UTF-8"))
    };
    let exec = std::iter::once(&app.program)
        .chain(&app.args)
        .map(text)
        .collect::<io::Result<Vec<_>>>()?
        .join(" ");
    let mut entry = format!(
        "[Desktop Entry]\nType=Application\nName={}\nExec={}\n",
        escape(&app.name),
        escape(&exec)
    );
    for (key, value) in [("Comment", &app.comment), ("Icon", &app.icon_name)] {
        if let Some(value) = value {
            let _ = writeln!(entry, "{key}={}", escape(value));
        }
    }
    Ok(entry)
}

/// One `Exec` argument: quoted when it holds a reserved character, with
/// `"`, `` ` ``, `$` and `\` escaped in the quotes, where no field code
/// is read; else with `%` doubled.
fn exec_arg(arg: &str) -> String {
    const RESERVED: &[char] = &[
        ' ', '\t', '\n', '"', '\'', '\\', '>', '<', '~', '|', '&', ';', '$', '*', '?', '#', '(',
        ')', '`',
    ];
    if !arg.is_empty() && !arg.contains(RESERVED) {
        return arg.replace('%', "%%");
    }
    let mut quoted = String::from("\"");
    for c in arg.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

fn mix_bytes(hash: &mut u64, bytes: &[u8]) {
    for &byte in bytes {
        *hash ^= u64::from(byte);
        *hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
}

fn mix_stat(hash: &mut u64, stat: &rustix::fs::Stat) {
    mix_bytes(hash, &stat.st_mtime.to_le_bytes());
    mix_bytes(hash, &stat.st_mtime_nsec.to_le_bytes());
    mix_bytes(hash, &stat.st_ctime.to_le_bytes());
    mix_bytes(hash, &stat.st_ctime_nsec.to_le_bytes());
    mix_bytes(hash, &stat.st_ino.to_le_bytes());
    mix_bytes(hash, &stat.st_size.to_le_bytes());
    mix_bytes(hash, &stat.st_uid.to_le_bytes());
    mix_bytes(hash, &stat.st_mode.to_le_bytes());
}

fn make_stamp(stat: &rustix::fs::Stat, shortcuts: u64) -> Stamp {
    Stamp {
        modified: (i128::from(stat.st_mtime), i128::from(stat.st_mtime_nsec)),
        inode: stat.st_ino,
        device: i128::from(stat.st_dev),
        shortcuts,
    }
}

/// Shortens `text` to at most `max_bytes` on a UTF-8 character boundary.
fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// A `string` value with backslashes and line breaks escaped.
fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\t' => escaped.push_str("\\t"),
            '\r' => escaped.push_str("\\r"),
            other => escaped.push(other),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;

    /// A fresh home with `outside` beside it, deleted when dropped.
    struct Home(PathBuf);

    impl Home {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("hotseat-desktop-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(path.join("home")).expect("home");
            fs::create_dir_all(path.join("outside")).expect("outside");
            Self(path)
        }

        fn desktop_dir(&self) -> DesktopDir {
            DesktopDir::new(&self.0.join("home"), None, Vec::new(), "chromium".into())
        }

        fn desktop(&self) -> PathBuf {
            self.0.join("home/Desktop")
        }

        fn outside(&self) -> PathBuf {
            self.0.join("outside")
        }

        /// Makes the desktop folder holding `files`, by name and text.
        fn with(&self, files: &[(&str, &str)]) -> &Self {
            fs::create_dir_all(self.desktop()).expect("desktop");
            for (name, text) in files {
                fs::write(self.desktop().join(name), text).expect("writes");
            }
            self
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(self.desktop())
                .expect("lists")
                .map(|entry| {
                    entry
                        .expect("entry")
                        .file_name()
                        .into_string()
                        .expect("utf-8")
                })
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn app(id: &str, name: &str) -> AppEntry {
        AppEntry {
            id: id.to_owned(),
            name: name.to_owned(),
            comment: Some("Edit text files".to_owned()),
            program: "gnome-text-editor".into(),
            args: vec![
                "--title".into(),
                "My \"Notes\" 100%".into(),
                "--zoom=100%".into(),
            ],
            is_browser: false,
            icon: None,
            icon_name: Some("accessories-text-editor".to_owned()),
            ..AppEntry::default()
        }
    }

    fn labels(items: &[DesktopItem]) -> Vec<&str> {
        items.iter().map(DesktopItem::label).collect()
    }

    #[test]
    fn folders_shortcuts_and_files_are_shown_sorted_without_hidden_ones() {
        let home = Home::new("scan");
        home.with(&[
            (
                "editor.desktop",
                "[Desktop Entry]\nType=Application\nName=Text Editor\nExec=gnome-text-editor\n",
            ),
            ("broken.desktop", "[Desktop Entry]\nType=Link\nName=Docs\n"),
            ("zeta.PNG", ""),
            ("Alpha.pdf", ""),
            ("main.rs", ""),
            ("backup.tar.gz", ""),
            ("notes.md", ""),
            ("README", ""),
            (".hidden", ""),
        ]);
        fs::create_dir_all(home.desktop().join("projects")).expect("folder");
        fs::create_dir_all(home.desktop().join("Archive")).expect("folder");
        fs::create_dir_all(home.desktop().join(".secret")).expect("folder");

        let items = home.desktop_dir().scan();
        assert_eq!(
            labels(&items),
            [
                "Archive",
                "projects",
                "Alpha.pdf",
                "backup.tar.gz",
                "broken.desktop",
                "main.rs",
                "notes.md",
                "README",
                "Text Editor",
                "zeta.PNG",
            ]
        );
        let kind = |label: &str| {
            &items
                .iter()
                .find(|item| item.label() == label)
                .expect("shown")
                .kind
        };
        assert_eq!(kind("Archive"), &DesktopKind::Folder);
        assert_eq!(kind("zeta.PNG"), &DesktopKind::File(Glyph::Image));
        assert_eq!(kind("Alpha.pdf"), &DesktopKind::File(Glyph::Pdf));
        assert_eq!(kind("main.rs"), &DesktopKind::File(Glyph::Code));
        assert_eq!(kind("backup.tar.gz"), &DesktopKind::File(Glyph::Archive));
        assert_eq!(kind("notes.md"), &DesktopKind::File(Glyph::Text));
        assert_eq!(kind("README"), &DesktopKind::File(Glyph::File));
        // An entry that starts no app is shown as the file it is.
        assert_eq!(kind("broken.desktop"), &DesktopKind::File(Glyph::File));
        let DesktopKind::Shortcut(editor) = kind("Text Editor") else {
            panic!("a shortcut");
        };
        assert_eq!(editor.id, "editor");
        assert_eq!(editor.program, "gnome-text-editor");
    }

    #[test]
    fn links_show_only_what_they_point_at_inside_the_desktop() {
        let home = Home::new("links");
        home.with(&[("inside.txt", "")]);
        fs::create_dir_all(home.desktop().join("folder")).expect("folder");
        fs::write(
            home.outside().join("evil.desktop"),
            "[Desktop Entry]\nType=Application\nName=Evil\nExec=evil\n",
        )
        .expect("writes");
        fs::write(home.outside().join("secret.txt"), "").expect("writes");
        let link = |target: PathBuf, name: &str| {
            symlink(target, home.desktop().join(name)).expect("symlink");
        };
        link(home.desktop().join("inside.txt"), "alias.txt");
        link(home.desktop().join("folder"), "folder link");
        link(home.outside().join("secret.txt"), "secret.txt");
        link(home.outside(), "outside");
        link(home.outside().join("evil.desktop"), "evil.desktop");
        // A shortcut linked from inside is still no shortcut.
        fs::copy(
            home.outside().join("evil.desktop"),
            home.desktop().join("folder/real.desktop"),
        )
        .expect("copies");
        link(home.desktop().join("folder/real.desktop"), "linked.desktop");
        link(home.desktop().join("missing"), "dangling");
        link(home.desktop(), "itself");

        let items = home.desktop_dir().scan();
        let found: Vec<(&str, &DesktopKind, bool)> = items
            .iter()
            .map(|item| (item.label(), &item.kind, item.link))
            .collect();
        assert_eq!(
            found,
            [
                ("folder", &DesktopKind::Folder, false),
                ("folder link", &DesktopKind::Folder, true),
                ("alias.txt", &DesktopKind::File(Glyph::Text), true),
                ("inside.txt", &DesktopKind::File(Glyph::Text), false),
                ("linked.desktop", &DesktopKind::File(Glyph::File), true),
            ]
        );
    }

    #[test]
    fn a_desktop_that_is_a_link_or_missing_shows_nothing() {
        let home = Home::new("desktop-link");
        assert_eq!(home.desktop_dir().scan(), []);
        assert_eq!(home.desktop_dir().stamp(&[]), None);
        fs::write(home.outside().join("note.txt"), "").expect("writes");
        symlink(home.outside(), home.desktop()).expect("symlink");
        assert_eq!(home.desktop_dir().scan(), []);
        assert!(home.desktop_dir().create_folder().is_err());
        assert!(home.desktop_dir().delete("note.txt").is_err());
        assert!(home.outside().join("note.txt").exists());
    }

    #[test]
    fn special_files_and_shortcuts_others_own_are_left_out_or_plain() {
        let home = Home::new("special");
        home.with(&[(
            "editor.desktop",
            "[Desktop Entry]\nType=Application\nName=Text Editor\nExec=gnome-text-editor\n",
        )]);
        let made = std::process::Command::new("mkfifo")
            .arg(home.desktop().join("pipe.desktop"))
            .status()
            .expect("mkfifo runs");
        assert!(made.success());
        let me = rustix::process::getuid().as_raw();
        let someone = SeatUser {
            uid: me.wrapping_add(1),
            gid: 0,
        };
        let desktop = DesktopDir {
            owner: Some(someone),
            ..home.desktop_dir()
        };
        let items: Vec<(String, DesktopKind)> = desktop
            .scan()
            .into_iter()
            .map(|item| (item.name, item.kind))
            .collect();
        assert_eq!(
            items,
            [("editor.desktop".to_owned(), DesktopKind::File(Glyph::File))],
            "a FIFO is left out, and someone else's shortcut is a plain file"
        );
    }

    #[test]
    fn at_most_the_first_entries_are_shown() {
        let home = Home::new("flood");
        home.with(&[]);
        for index in 0..(MAX_DESKTOP_ENTRIES + 20) {
            fs::write(home.desktop().join(format!("file {index:04}.txt")), "").expect("writes");
        }
        assert_eq!(home.desktop_dir().scan().len(), MAX_DESKTOP_ENTRIES);
    }

    #[test]
    fn the_stamp_changes_when_the_folder_does() {
        let home = Home::new("stamp");
        home.with(&[]);
        let desktop = home.desktop_dir();
        let before = desktop.stamp(&[]).expect("a folder");
        assert_eq!(desktop.stamp(&[]), Some(before));
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(home.desktop().join("new.txt"), "").expect("writes");
        assert_ne!(desktop.stamp(&[]), Some(before));
    }

    #[test]
    fn new_folders_are_numbered_and_make_the_desktop_first() {
        let home = Home::new("new-folder");
        let desktop = home.desktop_dir();
        assert_eq!(desktop.create_folder().expect("made"), "New folder");
        assert_eq!(desktop.create_folder().expect("made"), "New folder 2");
        fs::write(home.desktop().join("New folder 3"), "").expect("a file");
        assert_eq!(desktop.create_folder().expect("made"), "New folder 4");
        assert!(home.desktop().join("New folder 4").is_dir());
    }

    #[test]
    fn new_text_files_are_numbered_and_never_written_through_a_link() {
        let home = Home::new("new-text-file");
        let desktop = home.desktop_dir();
        assert_eq!(desktop.create_text_file().expect("made"), "Untitled.txt");
        assert_eq!(desktop.create_text_file().expect("made"), "Untitled 2.txt");
        // A link planted where the next would go is skipped, as `O_EXCL`
        // never follows it.
        let target = home.outside().join("kept");
        fs::write(&target, "kept").expect("writes");
        symlink(&target, home.desktop().join("Untitled 3.txt")).expect("symlink");
        assert_eq!(desktop.create_text_file().expect("made"), "Untitled 4.txt");
        assert_eq!(fs::read_to_string(&target).expect("kept"), "kept");
        assert_eq!(
            fs::read(home.desktop().join("Untitled 4.txt")).expect("made"),
            b""
        );
    }

    #[test]
    fn screenshots_are_saved_numbered_readable_and_never_through_a_link() {
        use std::os::unix::fs::PermissionsExt;

        let home = Home::new("screenshot");
        let desktop = home.desktop_dir();
        let stem = "Screenshot 2026-12-11 at 14.05.09";
        // The desktop's folder is made for the first.
        assert_eq!(
            desktop.save_png(stem, b"first").expect("saved"),
            "Screenshot 2026-12-11 at 14.05.09.png"
        );
        assert_eq!(
            desktop.save_png(stem, b"second").expect("saved"),
            "Screenshot 2026-12-11 at 14.05.09 2.png"
        );
        let target = home.outside().join("kept");
        fs::write(&target, "kept").expect("writes");
        symlink(&target, home.desktop().join(format!("{stem} 3.png"))).expect("symlink");
        assert_eq!(
            desktop.save_png(stem, b"fourth").expect("saved"),
            "Screenshot 2026-12-11 at 14.05.09 4.png"
        );
        assert_eq!(fs::read_to_string(&target).expect("kept"), "kept");
        let saved = home.desktop().join(format!("{stem} 4.png"));
        assert_eq!(fs::read(&saved).expect("saved"), b"fourth");
        let mode = fs::metadata(&saved).expect("saved").permissions().mode();
        assert_eq!(mode & 0o777 & !0o022, 0o644 & !0o022, "{mode:o}");
    }

    #[test]
    fn a_terminal_opens_only_in_a_real_folder_in_the_home() {
        let home = Home::new("terminal");
        home.with(&[("notes.md", "notes")]);
        fs::create_dir_all(home.desktop().join("Projects/site")).expect("folder");
        symlink(
            home.desktop().join("Projects"),
            home.desktop().join("alias"),
        )
        .expect("symlink");
        symlink(home.outside(), home.desktop().join("out")).expect("symlink");
        let desktop = home.desktop_dir();
        let opens = |path: PathBuf| desktop.home_folder(&path).map(drop);
        for folder in ["home", "home/Desktop", "home/Desktop/Projects/site"] {
            assert!(opens(home.0.join(folder)).is_ok(), "{folder}");
        }
        for refused in [
            home.desktop().join("alias"),
            home.desktop().join("alias/site"),
            home.desktop().join("out"),
            home.desktop().join("notes.md"),
            home.desktop().join("missing"),
            home.desktop().join("../../outside"),
            home.outside(),
            PathBuf::from("Desktop"),
        ] {
            assert!(opens(refused.clone()).is_err(), "{refused:?}");
        }
        assert_eq!(
            opens(home.outside()).map_err(|error| error.kind()),
            Err(io::ErrorKind::PermissionDenied)
        );
    }

    #[test]
    fn an_icons_properties_say_what_it_is_without_following_a_link() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, UNIX_EPOCH};

        let home = Home::new("properties");
        home.with(&[("notes.md", "notes")]);
        let notes = home.desktop().join("notes.md");
        fs::set_permissions(&notes, fs::Permissions::from_mode(0o755)).expect("chmod");
        let modified = UNIX_EPOCH + Duration::from_secs(1_773_300_001);
        File::options()
            .write(true)
            .open(&notes)
            .and_then(|file| file.set_modified(modified))
            .expect("touches");
        for name in ["a", "b", ".hidden"] {
            fs::create_dir_all(home.desktop().join("Projects").join(name)).expect("folder");
        }
        fs::set_permissions(
            home.desktop().join("Projects"),
            fs::Permissions::from_mode(0o750),
        )
        .expect("chmod");
        symlink(home.outside(), home.desktop().join("out")).expect("symlink");
        let desktop = home.desktop_dir();
        let location = home.desktop().to_string_lossy().into_owned();

        assert_eq!(
            desktop.properties("notes.md").expect("read"),
            Properties {
                name: "notes.md".to_owned(),
                kind: "MD document".to_owned(),
                location: location.clone(),
                size: "5 bytes".to_owned(),
                modified: "12 Mar 2026, 07:20".to_owned(),
                permissions: "rwxr-xr-x".to_owned(),
            }
        );
        let folder = desktop.properties("Projects").expect("read");
        assert_eq!(
            (folder.kind.as_str(), folder.size.as_str()),
            ("Folder", "3 items")
        );
        assert_eq!(folder.permissions, "rwxr-x---");
        assert_eq!(folder.location, location);
        let link = desktop.properties("out").expect("read");
        assert_eq!(link.kind, "Link", "the link itself, not the folder");
        assert!(desktop.properties("missing").is_err());
        assert!(desktop.properties("../outside").is_err());
    }

    #[test]
    fn renaming_takes_only_a_plain_free_name() {
        let home = Home::new("rename");
        home.with(&[("a.txt", "a"), ("b.txt", "b")]);
        let desktop = home.desktop_dir();
        for refused in ["", ".", "..", "x/y", "../a.txt", "tab\there", "nul\0"] {
            let error = desktop.rename("a.txt", refused).expect_err(refused);
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{refused:?}");
        }
        assert_eq!(
            desktop.rename("a.txt", "b.txt").expect_err("taken").kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            fs::read_to_string(home.desktop().join("b.txt")).expect("kept"),
            "b"
        );
        desktop.rename("a.txt", "Q1 report.txt").expect("renames");
        assert_eq!(home.names(), ["Q1 report.txt", "b.txt"]);
        assert!(desktop.rename("../outside", "x").is_err());
        assert!(home.outside().exists());
    }

    #[test]
    fn deleting_never_follows_a_link_out() {
        let home = Home::new("delete");
        home.with(&[("note.txt", "")]);
        fs::write(home.outside().join("keep.txt"), "keep").expect("writes");
        fs::create_dir_all(home.desktop().join("folder/inner")).expect("folder");
        fs::write(home.desktop().join("folder/inner/a.txt"), "").expect("writes");
        // Links in the folder deleted point out of it.
        symlink(home.outside(), home.desktop().join("folder/out")).expect("symlink");
        symlink(home.outside(), home.desktop().join("outside link")).expect("symlink");
        let desktop = home.desktop_dir();

        desktop.delete("folder").expect("deletes the folder");
        desktop.delete("outside link").expect("deletes the link");
        desktop.delete("note.txt").expect("deletes the file");
        assert_eq!(home.names(), Vec::<String>::new());
        assert_eq!(
            fs::read_to_string(home.outside().join("keep.txt")).expect("kept"),
            "keep"
        );
        for refused in ["..", "../outside", ""] {
            assert_eq!(
                desktop.delete(refused).expect_err(refused).kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert!(home.outside().join("keep.txt").exists());
    }

    #[test]
    fn icons_go_to_the_trash_and_it_empties_for_good() {
        let home = Home::new("trash");
        home.with(&[("note.txt", "note")]);
        fs::create_dir_all(home.desktop().join("Trash")).expect("a folder called Trash");
        let desktop = home.desktop_dir();
        assert!(!desktop.trash_full());
        for refused in ["", "..", "../outside", TRASH_ITEM_NAME] {
            assert_eq!(
                desktop.trash(refused).expect_err(refused).kind(),
                io::ErrorKind::InvalidInput
            );
        }
        desktop.trash("note.txt").expect("trashed");
        desktop.trash("Trash").expect("a folder, whatever its name");
        assert!(desktop.trash_full());
        assert_eq!(home.names(), Vec::<String>::new());
        let trashed = trash::files_dir(&home.0.join("home"));
        assert_eq!(
            fs::read_to_string(trashed.join("note.txt")).expect("in the Trash"),
            "note"
        );
        desktop.empty_trash().expect("emptied");
        assert!(!desktop.trash_full());
        assert!(!trashed.join("note.txt").exists());
        assert_eq!(DesktopItem::trash(true).label(), "Trash");
        assert!(DesktopItem::trash(false).is_trash() && !DesktopItem::trash(false).is_folder());
    }

    #[test]
    fn a_shortcut_written_for_an_app_reads_back_as_it() {
        let home = Home::new("shortcut");
        let desktop = home.desktop_dir();
        let editor = app("org.gnome.TextEditor", "Text\\Editor");
        assert_eq!(
            desktop.add_app_shortcut(&editor).expect("written"),
            "org.gnome.TextEditor.desktop"
        );
        assert_eq!(
            desktop.add_app_shortcut(&editor).expect("written"),
            "org.gnome.TextEditor 2.desktop"
        );
        let items = desktop.scan();
        let first = items
            .iter()
            .find(|item| item.name == "org.gnome.TextEditor.desktop")
            .expect("listed");
        // Its command reads back as it was, written as its own `Exec`.
        let DesktopKind::Shortcut(read) = &first.kind else {
            panic!("{first:?} is a shortcut");
        };
        assert!(read.exec_template.is_some());
        let read = AppEntry {
            exec_template: None,
            ..(**read).clone()
        };
        assert_eq!(read, editor);
        // A link in the way is never written through.
        symlink(
            home.outside().join("target"),
            home.desktop().join("vendor-tool.desktop"),
        )
        .expect("symlink");
        assert_eq!(
            desktop
                .add_app_shortcut(&app("vendor/tool", "Tool"))
                .expect("written"),
            "vendor-tool 2.desktop"
        );
        assert!(!home.outside().join("target").exists());
    }

    #[test]
    fn the_browsers_shortcut_starts_it_as_the_seats_browser() {
        let home = Home::new("browser");
        let desktop = home.desktop_dir();
        let browser = AppEntry {
            id: "hotseat-browser".to_owned(),
            name: "Chromium".to_owned(),
            comment: None,
            program: "chromium".into(),
            args: Vec::new(),
            is_browser: true,
            icon: None,
            icon_name: Some("chromium".to_owned()),
            ..AppEntry::default()
        };
        desktop.add_app_shortcut(&browser).expect("written");
        let items = desktop.scan();
        assert_eq!(
            items[0].kind,
            DesktopKind::Shortcut(Box::new(AppEntry {
                exec_template: Some("chromium".to_owned()),
                ..browser
            })),
            "{items:?}"
        );
    }

    /// A files folder with `files`, by path and text.
    fn files_root(home: &Home, files: &[(&str, &str)]) -> FilesRoot {
        let root = home.0.join("files");
        for (path, text) in files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
            fs::write(path, text).expect("writes");
        }
        FilesRoot::new(root, None)
    }

    #[test]
    fn dropped_files_are_copied_onto_the_desktop_under_free_names() {
        let home = Home::new("drop");
        let files = files_root(&home, &[("report.pdf", "new"), ("drops/photo.png", "png")]);
        fs::create_dir_all(home.0.join("files/folder")).expect("folder");
        symlink(home.outside(), home.0.join("files/link")).expect("symlink");
        home.with(&[("report.pdf", "old")]);
        let desktop = home.desktop_dir();
        let paths = [
            "report.pdf",
            "drops/photo.png",
            "../outside",
            "/etc/passwd",
            "folder",
            "link",
            "missing.txt",
        ]
        .map(str::to_owned);

        assert_eq!(
            desktop
                .receive_dropped_files(&files, &paths, None)
                .expect("copies"),
            2
        );
        assert_eq!(home.names(), ["photo.png", "report 2.pdf", "report.pdf"]);
        let read = |name: &str| fs::read_to_string(home.desktop().join(name)).expect("reads");
        assert_eq!(read("report.pdf"), "old");
        assert_eq!(read("report 2.pdf"), "new");
        assert_eq!(read("photo.png"), "png");
    }

    #[test]
    fn files_dropped_on_a_folder_go_into_it_and_never_out() {
        let home = Home::new("drop-folder");
        let files = files_root(&home, &[("a.txt", "a")]);
        home.with(&[("plain.txt", "")]);
        fs::create_dir_all(home.desktop().join("Projects")).expect("folder");
        fs::write(home.desktop().join("Projects/a.txt"), "old").expect("writes");
        symlink(home.outside(), home.desktop().join("out")).expect("symlink");
        let desktop = home.desktop_dir();
        let paths = ["a.txt".to_owned()];

        assert_eq!(
            desktop
                .receive_dropped_files(&files, &paths, Some("Projects"))
                .expect("copies"),
            1
        );
        assert_eq!(
            fs::read_to_string(home.desktop().join("Projects/a 2.txt")).expect("copied"),
            "a"
        );
        for refused in ["out", "plain.txt", "..", "../outside", "Projects/.."] {
            assert!(
                desktop
                    .receive_dropped_files(&files, &paths, Some(refused))
                    .is_err(),
                "{refused}"
            );
        }
        assert_eq!(fs::read_dir(home.outside()).expect("lists").count(), 0);
    }

    #[test]
    fn where_icons_sit_is_saved_and_read_back_and_a_bad_file_is_ignored() {
        let home = Home::new("layout");
        let desktop = home.desktop_dir();
        assert_eq!(desktop.load_layout(), DesktopLayout::default(), "none yet");
        let layout = DesktopLayout {
            slots: [
                ("Trash".to_owned(), [0, 0]),
                ("notes.md".to_owned(), [3, 2]),
            ]
            .into_iter()
            .collect(),
            pinned_apps: Vec::new(),
        };
        desktop.save_layout(&layout).expect("saves");
        let file = home.0.join("home/.config/hotseat/desktop.json");
        assert_eq!(
            fs::read_to_string(&file).expect("written"),
            r#"{"slots":{"Trash":[0,0],"notes.md":[3,2]},"pinnedApps":[]}"#
        );
        assert_eq!(desktop.load_layout(), layout);

        for corrupt in ["{", r#"{"slots":{"a":[1]}}"#, r#"{"slots":{"a":[-1,0]}}"#] {
            fs::write(&file, corrupt).expect("writes");
            assert_eq!(desktop.load_layout(), DesktopLayout::default(), "{corrupt}");
        }
        let oversized = format!(
            r#"{{"slots":{{"{}":[0,0]}}}}"#,
            "a".repeat(MAX_LAYOUT_BYTES)
        );
        fs::write(&file, oversized).expect("writes");
        assert_eq!(desktop.load_layout(), DesktopLayout::default(), "too large");

        // A link is never read, and saving replaces it rather than writing
        // through it.
        fs::write(
            home.outside().join("desktop.json"),
            r#"{"slots":{"x":[1,1]}}"#,
        )
        .expect("writes");
        fs::remove_file(&file).expect("removes");
        symlink(home.outside().join("desktop.json"), &file).expect("symlink");
        assert_eq!(desktop.load_layout(), DesktopLayout::default(), "a link");
        desktop.save_layout(&layout).expect("saves");
        assert!(!fs::symlink_metadata(&file).expect("there").is_symlink());
        assert_eq!(
            fs::read_to_string(home.outside().join("desktop.json")).expect("kept"),
            r#"{"slots":{"x":[1,1]}}"#
        );
    }

    #[test]
    fn pinned_apps_are_saved_and_read_back_each_once_and_no_more_than_fit() {
        let home = Home::new("pinned");
        let desktop = home.desktop_dir();
        let layout = DesktopLayout {
            slots: BTreeMap::new(),
            pinned_apps: vec!["files.desktop".to_owned(), "editor.desktop".to_owned()],
        };
        desktop.save_layout(&layout).expect("saves");
        assert_eq!(desktop.load_layout(), layout);

        // A file from before apps could be pinned has none.
        let file = home.0.join("home/.config/hotseat/desktop.json");
        fs::write(&file, r#"{"slots":{"notes.md":[1,2]}}"#).expect("writes");
        let old = desktop.load_layout();
        assert_eq!(old.slots.get("notes.md"), Some(&[1, 2]));
        assert_eq!(old.pinned_apps, Vec::<String>::new());

        // Each app once, in its first place, and only as many as fit.
        let ids: Vec<String> = ["a", "b", "a"]
            .into_iter()
            .map(str::to_owned)
            .chain((0..2 * MAX_PINNED_APPS).map(|n| format!("app{n}")))
            .collect();
        let saved = DesktopLayout {
            slots: BTreeMap::new(),
            pinned_apps: ids,
        };
        desktop.save_layout(&saved).expect("saves");
        let pinned = desktop.load_layout().pinned_apps;
        assert_eq!(pinned.len(), MAX_PINNED_APPS);
        assert_eq!(pinned[..3], ["a", "b", "app0"]);
        assert_eq!(pinned.last().map(String::as_str), Some("app13"));
    }

    #[test]
    fn a_shortcut_opened_by_path_is_read_only_inside_the_home_never_through_a_link() {
        let home = Home::new("shortcut-at");
        let entry = "[Desktop Entry]\nType=Application\nName=Text Editor\nExec=gnome-text-editor\n";
        home.with(&[("editor.desktop", entry)]);
        fs::create_dir_all(home.desktop().join("Apps/More")).expect("folder");
        fs::write(home.desktop().join("Apps/More/editor.desktop"), entry).expect("writes");
        fs::write(home.outside().join("editor.desktop"), entry).expect("writes");
        symlink(home.outside(), home.desktop().join("out")).expect("symlink");
        let desktop = home.desktop_dir();
        let name = |path: PathBuf| desktop.shortcut_at(&path).map(|app| app.name);

        assert_eq!(
            name(home.desktop().join("editor.desktop")).as_deref(),
            Some("Text Editor")
        );
        assert_eq!(
            name(home.desktop().join("Apps/More/editor.desktop")).as_deref(),
            Some("Text Editor"),
            "nested in the home"
        );
        assert_eq!(name(home.outside().join("editor.desktop")), None, "outside");
        assert_eq!(
            name(home.desktop().join("../../outside/editor.desktop")),
            None,
            "climbing out"
        );
        assert_eq!(
            name(home.desktop().join("out/editor.desktop")),
            None,
            "through a linked folder"
        );
        assert_eq!(name(PathBuf::from("editor.desktop")), None, "relative");
    }

    #[test]
    fn icons_move_into_a_folder_under_free_names_and_never_out() {
        let home = Home::new("move-into");
        home.with(&[("a.txt", "new"), ("b.txt", "b")]);
        fs::create_dir_all(home.desktop().join("Projects/Sub")).expect("folder");
        fs::create_dir_all(home.desktop().join("Sub")).expect("folder");
        fs::write(home.desktop().join("Projects/a.txt"), "old").expect("writes");
        symlink(home.outside(), home.desktop().join("out")).expect("symlink");
        let desktop = home.desktop_dir();
        let names =
            ["a.txt", "b.txt", "Sub", "Projects", "../x", TRASH_ITEM_NAME].map(str::to_owned);

        assert_eq!(
            desktop.move_into_folder(&names, "Projects").expect("moves"),
            3
        );
        assert_eq!(home.names(), ["Projects", "out"]);
        let inside = |name: &str| home.desktop().join("Projects").join(name);
        assert_eq!(fs::read_to_string(inside("a.txt")).expect("kept"), "old");
        assert_eq!(fs::read_to_string(inside("a 2.txt")).expect("moved"), "new");
        assert_eq!(fs::read_to_string(inside("b.txt")).expect("moved"), "b");
        assert!(inside("Sub").is_dir() && inside("Sub 2").is_dir());

        home.with(&[("c.txt", "")]);
        for refused in ["out", "c.txt", "..", "missing"] {
            assert!(
                desktop
                    .move_into_folder(&["c.txt".to_owned()], refused)
                    .is_err(),
                "{refused}"
            );
        }
        assert_eq!(fs::read_dir(home.outside()).expect("lists").count(), 0);
    }

    #[test]
    fn ensure_dir_long_shortcut_ids_and_control_char_names_are_handled_safely() {
        let home = Home::new("edges");
        let desktop = home.desktop_dir();
        assert!(!home.desktop().exists());
        desktop.ensure_dir().expect("creates Desktop");
        assert!(home.desktop().is_dir());

        // Control characters in filenames are skipped by scan so every shown
        // icon can be renamed or deleted cleanly.
        fs::write(home.desktop().join("bad\nname.txt"), "x").expect("writes");
        fs::write(home.desktop().join("good.txt"), "x").expect("writes");
        let names: Vec<String> = desktop.scan().into_iter().map(|item| item.name).collect();
        assert_eq!(names, ["good.txt"]);

        // An overlong app id is truncated on a UTF-8 boundary so `.desktop`
        // and any collision suffix still fit in one file name segment.
        let long_app = AppEntry {
            id: "é".repeat(200),
            name: "Long App".to_owned(),
            comment: None,
            program: "/usr/bin/true".into(),
            args: Vec::new(),
            is_browser: false,
            icon: None,
            icon_name: None,
            ..AppEntry::default()
        };
        let created = desktop
            .add_app_shortcut(&long_app)
            .expect("truncates and creates");
        assert!(created.ends_with(".desktop"));
        assert!(created.len() <= MAX_FILE_SEGMENT_LEN);

        // Editing an existing `.desktop` file in place changes `stamp()` even
        // though the directory's own mtime does not change.
        let items = desktop.scan();
        let before = desktop.stamp(&items).expect("stamp before");
        let shortcut_path = home.desktop().join(&created);
        fs::write(
            &shortcut_path,
            "[Desktop Entry]\nType=Application\nName=Updated Name\nExec=/usr/bin/true\n",
        )
        .expect("rewrites");
        let after = desktop.stamp(&items).expect("stamp after");
        assert_ne!(before, after, "in-place shortcut edit updates stamp");
    }

    /// Makes `home/Files` holding `files`, by path in it and text; a path
    /// ending in `/` is a folder.
    fn files_in_home(home: &Home, files: &[(&str, &str)]) -> PathBuf {
        let dir = home.0.join("home/Files");
        fs::create_dir_all(&dir).expect("files");
        for (name, text) in files {
            match name.strip_suffix('/') {
                Some(folder) => fs::create_dir_all(dir.join(folder)).expect("folder"),
                None => fs::write(dir.join(name), text).expect("writes"),
            }
        }
        dir
    }

    /// The names a paste made, and the names of what failed.
    fn outcome(pasted: &Pasted) -> (Vec<&str>, Vec<&str>) {
        (
            pasted.made.iter().map(String::as_str).collect(),
            pasted
                .failed
                .iter()
                .map(|(name, _)| name.as_str())
                .collect(),
        )
    }

    #[test]
    fn pasted_files_and_folders_are_copied_with_links_as_links_under_free_names() {
        let home = Home::new("paste-copy");
        home.with(&[("a.txt", "old")]);
        let files = files_in_home(
            &home,
            &[
                ("a.txt", "new"),
                ("tree/", ""),
                ("tree/inner.txt", "inner"),
                ("tree/sub/", ""),
                ("tree/sub/deep.txt", "deep"),
            ],
        );
        symlink("inner.txt", files.join("tree/link")).expect("symlink");
        symlink(home.outside(), files.join("tree/out")).expect("symlink");
        let desktop = home.desktop_dir();
        let paths = [files.join("a.txt"), files.join("tree")];

        let pasted = desktop.paste(&paths, false, None);
        assert_eq!(outcome(&pasted), (vec!["a 2.txt", "tree"], vec![]));
        let on_desktop = |name: &str| home.desktop().join(name);
        assert_eq!(
            fs::read_to_string(on_desktop("a.txt")).expect("kept"),
            "old"
        );
        assert_eq!(
            fs::read_to_string(on_desktop("a 2.txt")).expect("copied"),
            "new"
        );
        assert_eq!(
            fs::read_to_string(on_desktop("tree/sub/deep.txt")).expect("copied"),
            "deep"
        );
        for (link, target) in [
            ("tree/link", PathBuf::from("inner.txt")),
            ("tree/out", home.outside()),
        ] {
            let copied = on_desktop(link);
            assert!(
                fs::symlink_metadata(&copied).expect("there").is_symlink(),
                "{link} copied as a link"
            );
            assert_eq!(fs::read_link(&copied).expect("a link"), target);
        }
        assert!(paths.iter().all(|path| path.exists()), "copied, not moved");

        // Pasted again, each takes the next free name.
        let pasted = desktop.paste(&paths, false, None);
        assert_eq!(outcome(&pasted), (vec!["a 3.txt", "tree 2"], vec![]));
    }

    #[test]
    fn a_cut_moves_and_one_already_there_keeps_its_name() {
        let home = Home::new("paste-cut");
        home.with(&[("notes.txt", "notes")]);
        fs::create_dir_all(home.desktop().join("Projects")).expect("folder");
        let files = files_in_home(&home, &[("b.txt", "b"), ("c.txt", "c")]);
        let desktop = home.desktop_dir();

        let pasted = desktop.paste(
            &[files.join("b.txt"), home.desktop().join("notes.txt")],
            true,
            None,
        );
        assert_eq!(outcome(&pasted), (vec!["b.txt", "notes.txt"], vec![]));
        assert!(!files.join("b.txt").exists(), "moved");
        assert_eq!(home.names(), ["Projects", "b.txt", "notes.txt"]);

        let pasted = desktop.paste(&[files.join("c.txt")], true, Some("Projects"));
        assert_eq!(outcome(&pasted), (vec!["c.txt"], vec![]));
        assert_eq!(
            fs::read_to_string(home.desktop().join("Projects/c.txt")).expect("moved"),
            "c"
        );
        assert!(!files.join("c.txt").exists());
    }

    #[test]
    fn pastes_from_out_of_the_home_through_a_link_or_into_themselves_are_refused() {
        let home = Home::new("paste-refused");
        fs::create_dir_all(home.desktop().join("Projects/Sub")).expect("folder");
        let files = files_in_home(&home, &[("a.txt", "a")]);
        fs::write(home.outside().join("secret.txt"), "secret").expect("writes");
        symlink(&files, home.0.join("home/linked")).expect("symlink");
        let desktop = home.desktop_dir();

        for cut in [false, true] {
            let pasted = desktop.paste(
                &[
                    home.outside().join("secret.txt"),
                    home.0.join("home/Files/../Files/a.txt"),
                    home.0.join("home/linked/a.txt"),
                    PathBuf::from("/"),
                ],
                cut,
                None,
            );
            assert_eq!(
                outcome(&pasted),
                (vec![], vec!["secret.txt", "a.txt", "a.txt", "/"]),
                "cut: {cut}"
            );
            let kinds: Vec<io::ErrorKind> = pasted
                .failed
                .iter()
                .map(|(_, error)| error.kind())
                .collect();
            assert_eq!(
                kinds[..2],
                [io::ErrorKind::PermissionDenied, io::ErrorKind::InvalidInput]
            );

            // A folder into itself, or into a folder in it.
            for folder in [home.desktop().join("Projects"), home.desktop()] {
                let pasted = desktop.paste(std::slice::from_ref(&folder), cut, Some("Projects"));
                assert_eq!(pasted.made, Vec::<String>::new(), "{}", folder.display());
                assert_eq!(pasted.failed[0].1.kind(), io::ErrorKind::InvalidInput);
            }
        }
        assert_eq!(home.names(), ["Projects"]);
        assert_eq!(
            fs::read_dir(home.desktop().join("Projects"))
                .expect("lists")
                .count(),
            1
        );
        assert!(files.join("a.txt").is_file());
        assert!(home.outside().join("secret.txt").is_file());
    }

    #[test]
    fn a_copy_that_fails_part_way_leaves_nothing_behind() {
        let home = Home::new("paste-partial");
        home.with(&[]);
        let files = files_in_home(&home, &[("tree/", ""), ("tree/ok.txt", "ok")]);
        // A pipe can't be copied: the folder holding it fails whole.
        let made = std::process::Command::new("mkfifo")
            .arg(files.join("tree/pipe"))
            .status()
            .expect("mkfifo runs");
        assert!(made.success());
        let desktop = home.desktop_dir();

        let pasted = desktop.paste(&[files.join("tree"), files.join("tree/pipe")], false, None);
        assert_eq!(outcome(&pasted), (vec![], vec!["tree", "pipe"]));
        for (_, error) in &pasted.failed {
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        }
        assert_eq!(home.names(), Vec::<String>::new(), "nothing left behind");
        assert!(files.join("tree/ok.txt").is_file());
    }

    #[test]
    fn a_paste_past_its_bytes_fails_and_leaves_nothing_behind() {
        let home = Home::new("paste-bytes");
        home.with(&[]);
        let files = files_in_home(
            &home,
            &[("tree/", ""), ("tree/a.txt", "a"), ("small.txt", "small")],
        );
        // Sparse, so the test writes nothing: the copy fails before it
        // reads a byte.
        File::create(files.join("tree/huge.bin"))
            .and_then(|file| file.set_len(MAX_COPY_BYTES + 1))
            .expect("sparse file");
        let desktop = home.desktop_dir();

        let pasted = desktop.paste(&[files.join("tree"), files.join("small.txt")], false, None);
        assert_eq!(outcome(&pasted), (vec!["small.txt"], vec!["tree"]));
        assert_eq!(pasted.failed[0].1.kind(), io::ErrorKind::QuotaExceeded);
        assert_eq!(home.names(), ["small.txt"], "the folder's copy went whole");
        assert!(files.join("tree/huge.bin").is_file());
    }

    #[test]
    fn a_paste_past_its_entries_fails_and_leaves_nothing_behind() {
        let home = Home::new("paste-entries");
        home.with(&[]);
        let files = files_in_home(&home, &[("tree/", ""), ("small.txt", "small")]);
        // With the folder itself, one more than a paste may copy.
        for n in 0..MAX_COPY_ENTRIES {
            fs::write(files.join(format!("tree/{n}.txt")), "").expect("writes");
        }
        let desktop = home.desktop_dir();

        // The folder fails as soon as it is seen to hold too much, before
        // anything of it is copied, so what comes after it still fits.
        let pasted = desktop.paste(&[files.join("tree"), files.join("small.txt")], false, None);
        assert_eq!(outcome(&pasted), (vec!["small.txt"], vec!["tree"]));
        assert_eq!(pasted.failed[0].1.kind(), io::ErrorKind::QuotaExceeded);
        assert_eq!(
            home.names(),
            ["small.txt"],
            "nothing of the folder left behind"
        );

        // The budget is each paste's own.
        let pasted = desktop.paste(&[files.join("small.txt")], false, None);
        assert!(pasted.failed.is_empty(), "{:?}", pasted.failed);
    }

    #[test]
    fn only_files_in_the_home_go_to_the_trash() {
        let home = Home::new("trash-paths");
        let files = files_in_home(&home, &[("a.txt", "a")]);
        fs::write(home.outside().join("x.txt"), "x").expect("writes");
        symlink(&files, home.0.join("home/linked")).expect("symlink");
        let desktop = home.desktop_dir();

        let failed = desktop.trash_paths(&[
            files.join("a.txt"),
            home.outside().join("x.txt"),
            home.0.join("home/linked/a.txt"),
        ]);
        let failed: Vec<&str> = failed.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(failed, ["x.txt", "a.txt"]);
        assert!(!files.join("a.txt").exists());
        assert!(home.0.join("home/.local/share/Trash/files/a.txt").is_file());
        assert!(home.outside().join("x.txt").is_file());
    }

    #[test]
    fn save_png_rejects_path_separators() {
        let home = Home::new("save-png-plain");
        let desktop = home.desktop_dir();
        for bad in ["../escape", "sub/shot", ""] {
            let err = desktop.save_png(bad, b"png").expect_err(bad);
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bad}");
        }
    }
}
