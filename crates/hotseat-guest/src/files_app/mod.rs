//! The built-in Files app (`hotseat-guest files`): the Seat user's folders
//! listed, sorted and searched, with files opened in the browser, handed
//! to the person's computer, and copied, moved, renamed, moved to the
//! Trash and deleted. It runs as the apps' user, so it can reach only what
//! that user can.

mod bookmarks;
pub(crate) mod table;
mod view;

use std::cmp::Ordering;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata};
use std::io;
use std::iter::Peekable;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::str::Chars;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use std::os::fd::AsFd;
use std::os::unix::fs::{FileExt, PermissionsExt};

use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, RenameFlags, Stat, openat, renameat_with, statat,
};
use rustix::io::Errno;
use rustix::process::geteuid;
use thiserror::Error;

pub use view::FilesView;

use crate::calendar::civil_from_days;
use crate::damage::Rect;
use crate::elf::{self, ElfKind};
use crate::files::open_dir;
use crate::shell_ipc::{self, ShellClient, ShellRequest};
use crate::time_zone::TimeZone;
use crate::trash;
use crate::ui::draw::with_alpha;
use crate::ui::icons::{AppIcon, Glyph};
use crate::ui::widgets::Ui;
use crate::ui::window::{self, WindowError};
use crate::{apps, mime};

/// The window's size when it opens.
pub const WINDOW_SIZE: (u32, u32) = (920, 600);
/// How many numbered names are tried for a copy before giving up.
pub(crate) const MAX_NAME_ATTEMPTS: u32 = 1000;
/// What a new text file is called, numbered when taken.
pub(crate) const UNTITLED: &str = "Untitled.txt";
/// The most items counted in a folder for its properties: a huge folder
/// says it holds more rather than stall whoever asked.
pub(crate) const MAX_COUNTED: usize = 10_000;
/// The deepest a folder opens in place in the list, below the folder
/// shown: deep enough for any real tree, and bounded however it nests.
const MAX_DEPTH: usize = 16;
/// Any of the execute bits: a file someone may run.
const EXECUTABLE: u32 = 0o111;
/// What a size no one knows shows as: a folder's in the list, or one that
/// can't be listed.
const UNKNOWN_SIZE: &str = "\u{2014}";
/// Extensions, lowercased, by the kind of file they name; images are
/// known by their MIME type.
const TEXTS: &[&str] = &[
    "txt", "md", "markdown", "rtf", "csv", "tsv", "log", "doc", "docx", "odt",
];
const CODE: &[&str] = &[
    "rs", "py", "js", "mjs", "cjs", "ts", "tsx", "jsx", "json", "toml", "yaml", "yml", "html",
    "htm", "css", "scss", "sh", "bash", "zsh", "c", "h", "cc", "cpp", "hpp", "go", "java", "kt",
    "rb", "php", "swift", "sql", "xml", "lua",
];
const ARCHIVES: &[&str] = &[
    "zip", "tar", "gz", "tgz", "bz2", "tbz2", "xz", "txz", "zst", "tzst", "7z", "rar",
];
/// Decimal units after bytes, as file sizes are shown.
const UNITS: [&str; 6] = ["KB", "MB", "GB", "TB", "PB", "EB"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Why Files couldn't run.
#[derive(Debug, Error)]
pub enum FilesError {
    /// There is no `XDG_RUNTIME_DIR` to find the desktop in.
    #[error("XDG_RUNTIME_DIR isn't set")]
    NoRuntimeDir,
    /// The desktop's shell socket didn't answer.
    #[error("the desktop didn't answer: {0}")]
    Shell(#[from] io::Error),
    /// The window couldn't open or failed.
    #[error(transparent)]
    Window(#[from] WindowError),
}

/// Opens the Files window on `dir`, the Trash when `trash`, or else the
/// Documents, and runs it until it is closed.
///
/// # Errors
///
/// When the desktop or its compositor can't be reached.
pub fn run(dir: Option<PathBuf>, trash: bool) -> Result<(), FilesError> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").ok_or(FilesError::NoRuntimeDir)?;
    let mut client = ShellClient::connect(&shell_ipc::socket_path(Path::new(&runtime_dir)))?;
    let info = client.request(&ShellRequest::GetInfo)?;
    let mut view = FilesView::new(info, crate::init::seat_home(None));
    if trash {
        view = view.trash();
    } else if let Some(dir) = dir {
        view = view.at(dir);
    }
    let socket = Path::new(&runtime_dir).join(crate::preview_app::SOCKET);
    let view = view.with_client(client).with_quick_look(socket);
    window::run(view, WINDOW_SIZE)?;
    Ok(())
}

/// Where the image keeps what every new home starts with: building the
/// image copies it into the Seat's home (`useradd --create-home`).
pub const HOME_SKELETON: &str = "/etc/skel";

/// The home's folder Files opens at and new text is saved in.
pub(crate) const DOCUMENTS: &str = "Documents";

/// The folders every home keeps, by name, in order: the folders the
/// image's home skeleton at `skel` holds ([`HOME_SKELETON`]), as the
/// image's own apps are those its own folders hold. The guest makes them
/// in a home without them, they lead the sidebar, and they are never
/// deleted, moved to the Trash, cut or renamed from Files, so nothing that
/// leads to them ever breaks. Hidden folders and links are none of them.
pub(crate) fn home_folders(skel: &Path) -> Vec<OsString> {
    const MAX_SKEL_ENTRIES: usize = 64;
    let Ok(dir) = open_dir(CWD, skel) else {
        return Vec::new();
    };
    let Ok(listed) = Dir::read_from(&dir) else {
        return Vec::new();
    };
    let mut names: Vec<OsString> = listed
        .flatten()
        .take(MAX_SKEL_ENTRIES)
        .filter_map(|entry| {
            let raw = entry.file_name();
            let bytes = raw.to_bytes();
            if bytes.is_empty() || bytes.starts_with(b".") {
                return None;
            }
            let stat = statat(&dir, raw, AtFlags::SYMLINK_NOFOLLOW).ok()?;
            (FileType::from_raw_mode(stat.st_mode) == FileType::Directory)
                .then(|| OsString::from_vec(bytes.to_vec()))
        })
        .collect();
    names.sort();
    names
}

/// Which of the home's own folders, `folders` in `home`, `path` is.
pub(crate) fn home_folder<'a>(
    home: &Path,
    folders: &'a [OsString],
    path: &Path,
) -> Option<&'a OsStr> {
    let name = path.file_name()?;
    if path.parent() != Some(home) {
        return None;
    }
    folders
        .iter()
        .find(|folder| *folder == name)
        .map(OsString::as_os_str)
}

/// The glyph the sidebar draws the home's own folder `name` with: its own
/// for the ones it knows, else a folder's.
pub(crate) fn home_folder_glyph(name: &OsStr) -> Glyph {
    match name.to_str() {
        Some("Desktop") => Glyph::Desktop,
        Some("Documents") => Glyph::Documents,
        Some("Downloads") => Glyph::Download,
        _ => Glyph::Folder,
    }
}

/// What a listed item is, by its type or its name's extension: the
/// desktop's icons too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Folder,
    Image,
    Pdf,
    Text,
    Code,
    Archive,
    /// A Debian package, which the Package Installer installs.
    Package,
    /// A program: an executable file that is an ELF program or a script
    /// ([`executable_kind`]), known by what it holds rather than its name.
    Program,
    /// A shared library: an ELF file only other programs load, never run.
    SharedLibrary,
    File,
}

impl Kind {
    /// A file's kind by its extension, ignoring case.
    pub(crate) fn of(name: &OsStr) -> Self {
        let Some(extension) = extension(name) else {
            return Self::File;
        };
        let is = |list: &[&str]| list.contains(&extension.as_str());
        let image =
            mime::mime_type_for(Path::new(name)).is_some_and(|mime| mime.starts_with("image/"));
        if image {
            Self::Image
        } else if extension == "pdf" {
            Self::Pdf
        } else if extension == "deb" {
            Self::Package
        } else if is(TEXTS) {
            Self::Text
        } else if is(CODE) {
            Self::Code
        } else if is(ARCHIVES) {
            Self::Archive
        } else {
            Self::File
        }
    }

    /// The glyph it is drawn with where it has no icon of its own
    /// ([`Kind::app_icon`]).
    pub(crate) const fn glyph(self) -> Glyph {
        match self {
            Self::Folder => Glyph::Folder,
            Self::Image => Glyph::Image,
            Self::Pdf => Glyph::Pdf,
            Self::Text => Glyph::Text,
            Self::Code => Glyph::Code,
            Self::Archive | Self::Package => Glyph::Archive,
            Self::Program | Self::SharedLibrary | Self::File => Glyph::File,
        }
    }

    /// The icon of the app that handles it, drawn in place of its glyph:
    /// a package's installer, an archive's extractor, or a generic
    /// executable program icon.
    pub(crate) const fn app_icon(self) -> Option<AppIcon> {
        match self {
            Self::Package => Some(AppIcon::PackageInstaller),
            Self::Archive => Some(AppIcon::ArchiveExtractor),
            Self::Program => Some(AppIcon::Program),
            _ => None,
        }
    }
}

/// What an item of `kind` called `name` is, as the Type column says:
/// "Folder", "File", "PNG image", "PDF document", "TAR.XZ archive" and
/// the like.
pub(crate) fn type_label(kind: Kind, name: &OsStr) -> String {
    match (kind, extension(name)) {
        (Kind::Folder, _) => "Folder".to_owned(),
        (Kind::Program, _) => "Program".to_owned(),
        (Kind::SharedLibrary, _) => "Shared library".to_owned(),
        (Kind::Package, _) => "Debian package".to_owned(),
        (_, None) => "File".to_owned(),
        (kind, Some(extension)) => {
            let noun = match kind {
                Kind::Image => "image",
                Kind::Pdf | Kind::Text => "document",
                Kind::Archive => "archive",
                _ => "file",
            };
            let tarred = kind == Kind::Archive
                && Path::new(name)
                    .file_stem()
                    .and_then(|stem| Path::new(stem).extension())
                    .is_some_and(|inner| inner.eq_ignore_ascii_case("tar"));
            let tar = if tarred { "TAR." } else { "" };
            format!("{tar}{} {noun}", extension.to_uppercase())
        }
    }
}

/// What the file `name` in `dir`, executable by someone, is by what it
/// holds: a program, an ELF program or a script, or a shared library
/// ([`crate::elf`]); `None` for anything else. Read without following a
/// link, taking a terminal or waiting on a FIFO.
pub(crate) fn executable_kind(dir: impl AsFd, name: impl rustix::path::Arg) -> Option<Kind> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY;
    let file = File::from(openat(dir, name, flags | OFlags::CLOEXEC, Mode::empty()).ok()?);
    match elf::kind_of(&file) {
        Some(ElfKind::Program) => return Some(Kind::Program),
        Some(ElfKind::SharedLibrary) => return Some(Kind::SharedLibrary),
        Some(ElfKind::Other) => return None,
        None => {}
    }
    let mut magic = [0; 2];
    file.read_exact_at(&mut magic, 0).ok()?;
    (magic == *b"#!").then_some(Kind::Program)
}

/// Draws an item's icon as Files lists it, filling `square`: `own`, an
/// app's or a shortcut's, else the icon of the app that handles its
/// `kind` ([`Kind::app_icon`]), else its kind's glyph, a folder's in the
/// accent; a `link` wears a small arrow at its corner. Faded by half when
/// `faded`, as a cut item is. Quick Look lists a folder's items so too.
pub(crate) fn draw_icon<A: Copy + PartialEq>(
    ui: &mut Ui<'_, A>,
    square: Rect,
    (own, kind, link): (Option<&AppIcon>, Kind, bool),
    faded: bool,
) {
    let opacity = if faded { 0.5 } else { 1.0 };
    let handler = kind.app_icon();
    if let Some(icon) = own.or(handler.as_ref()) {
        ui.app_icon_faded(icon, square, opacity);
    } else {
        let palette = ui.palette;
        let color = if kind == Kind::Folder {
            palette.accent
        } else {
            palette.text_muted
        };
        let color = if faded {
            with_alpha(color, color.alpha() / 2)
        } else {
            color
        };
        let center = (
            square.x() + square.width() / 2,
            square.y() + square.height() / 2,
        );
        ui.glyph(kind.glyph(), center, color);
    }
    if link {
        ui.link_badge(square, faded);
    }
}

/// `name`'s extension, lowercased: none for a dotfile's leading dot.
fn extension(name: &OsStr) -> Option<String> {
    Path::new(name)
        .extension()
        .map(|extension| extension.to_string_lossy().to_lowercase())
}

/// A listed item.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Entry {
    /// Its path from the folder shown: its name, or, in a folder opened in
    /// place, its folders' names before it.
    pub(crate) name: OsString,
    /// The name as shown: lossy where it isn't UTF-8, or the app's name
    /// for a shortcut.
    pub(crate) label: String,
    kind: Kind,
    /// "Folder", "File", "PNG image", "Application" and the like.
    pub(crate) type_label: String,
    /// A shortcut's app's icon, drawn in place of its kind's glyph.
    icon: Option<AppIcon>,
    /// A file's size; none for a folder or a broken link.
    size: Option<u64>,
    modified: Option<SystemTime>,
    /// Whether it is itself a regular file, not a link to one.
    regular: bool,
    /// Whether it is a link, shown as what it points at.
    link: bool,
    /// How many folders opened in place it is in.
    pub(crate) depth: usize,
}

impl Entry {
    /// The item called `name`, `regular` by its own type, with what its
    /// target's `metadata` says; without one it is a broken link.
    fn new(name: OsString, regular: bool, metadata: Option<&Metadata>) -> Self {
        let folder = metadata.is_some_and(Metadata::is_dir);
        let kind = if folder {
            Kind::Folder
        } else {
            Kind::of(&name)
        };
        Self {
            label: name.to_string_lossy().into_owned(),
            type_label: type_label(kind, &name),
            name,
            kind,
            icon: None,
            size: metadata.filter(|_| !folder).map(Metadata::len),
            modified: metadata.and_then(|metadata| metadata.modified().ok()),
            regular,
            link: false,
            depth: 0,
        }
    }

    /// An installed app, as the Applications view lists it by its id.
    fn app(app: &apps::AppEntry) -> Self {
        Self {
            name: app.id.clone().into(),
            label: app.name.clone(),
            kind: Kind::File,
            type_label: "Application".to_owned(),
            icon: Some(AppIcon::for_app(app)),
            size: None,
            modified: None,
            regular: false,
            link: false,
            depth: 0,
        }
    }

    /// It as the shortcut it is at `name` in `dir`, if it is one the user
    /// owns: its app's name and icon, the icon found in `icon_dirs`, read
    /// as the desktop reads it ([`apps::read_shortcut`]).
    fn with_shortcut_in(mut self, dir: impl AsFd, name: &Path, icon_dirs: &[PathBuf]) -> Self {
        let owner = Some(geteuid().as_raw());
        if self.regular
            && let (Some(app), _) = apps::read_shortcut(dir, name, icon_dirs, OsStr::new(""), owner)
        {
            self.icon = Some(AppIcon::for_app(&app));
            self.label = app.name;
            "Application".clone_into(&mut self.type_label);
        }
        self
    }

    /// It as the shortcut it is at `path`, if it is one the user owns.
    fn with_shortcut(self, path: &Path, icon_dirs: &[PathBuf]) -> Self {
        self.with_shortcut_in(CWD, path, icon_dirs)
    }

    const fn is_folder(&self) -> bool {
        matches!(self.kind, Kind::Folder)
    }

    /// Whether it opens in place: a folder, itself and not a link to one,
    /// so no tree opened in place ever loops, no deeper than
    /// [`MAX_DEPTH`].
    pub(crate) const fn expandable(&self) -> bool {
        self.is_folder() && !self.link && self.depth < MAX_DEPTH
    }

    /// Whether it, or a folder it is in, is hidden.
    pub(crate) fn hidden(&self) -> bool {
        Path::new(&self.name)
            .components()
            .any(|part| part.as_os_str().as_bytes().starts_with(b"."))
    }

    /// The path of the folder opened in place it is in, from the folder
    /// shown: empty at the top.
    pub(crate) fn parent(&self) -> &Path {
        Path::new(&self.name).parent().unwrap_or(Path::new(""))
    }
}

/// When what `stat` describes last changed, clamped cleanly on extreme timestamps.
pub(crate) fn stat_mtime(stat: &Stat) -> SystemTime {
    let seconds = stat.st_mtime;
    match u64::try_from(seconds) {
        Ok(after) => UNIX_EPOCH
            .checked_add(Duration::from_secs(after))
            .unwrap_or(UNIX_EPOCH),
        Err(_) => UNIX_EPOCH
            .checked_sub(Duration::from_secs(seconds.unsigned_abs()))
            .unwrap_or(UNIX_EPOCH),
    }
}

/// Attaches portable app-bundle icons to main executables in `entries`
/// listed under `base` (when an executable has a sibling `<name>.<ext>`
/// icon or matches its containing bundle folder), leaving helper binaries
/// with the generic [`AppIcon::Program`] icon.
pub(crate) fn attach_bundle_icons(base: &Path, home: &Path, entries: &mut [Entry]) {
    for entry in entries {
        if entry.kind != Kind::Program || entry.icon.is_some() {
            continue;
        }
        let rel = Path::new(&entry.name);
        let Some(exe_name) = rel.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        let dir = match rel.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => base.join(parent),
            _ => base.to_path_buf(),
        };
        if let Some(pixmap) = apps::executable_bundle_icon(&dir, exe_name, home, None) {
            entry.icon = Some(AppIcon::Image(pixmap));
        }
    }
}

/// The items in `dir`, unsorted. A link is shown as what it points at,
/// and a shortcut the user owns as its app, its icon found in `icon_dirs`.
fn list(dir: &Path, icon_dirs: &[PathBuf]) -> io::Result<Vec<Entry>> {
    let fd = openat(
        CWD,
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    list_fd(&fd, icon_dirs)
}

/// The items in the open directory `dir`, unsorted, reading every entry
/// directly relative to `dir` so a swapped path can never redirect it.
pub(crate) fn list_fd(dir: impl AsFd, icon_dirs: &[PathBuf]) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for item in Dir::read_from(&dir)? {
        let Ok(item) = item else {
            continue;
        };
        let name_c = item.file_name();
        let bytes = name_c.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let name = OsString::from_vec(bytes.to_vec());
        let entry = entry_in_dir(&dir, name).with_shortcut_in(
            &dir,
            Path::new(OsStr::from_bytes(bytes)),
            icon_dirs,
        );
        entries.push(entry);
    }
    Ok(entries)
}

/// The item called `name` in open directory `dir`; a link is shown as what
/// it points at, while `regular` and `link` reflect the entry itself.
fn entry_in_dir(dir: impl AsFd, name: OsString) -> Entry {
    let own = statat(&dir, name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW).ok();
    let link = own.is_some_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Symlink);
    let target = if link {
        statat(&dir, name.as_os_str(), AtFlags::empty()).ok()
    } else {
        own
    };
    let regular =
        own.is_some_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile);
    let folder =
        target.is_some_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Directory);
    let kind = if folder {
        Kind::Folder
    } else {
        Kind::of(&name)
    };
    let size = target
        .filter(|_| !folder)
        .and_then(|stat| u64::try_from(stat.st_size).ok());
    let modified = target.map(|stat| stat_mtime(&stat));
    let mut entry = Entry {
        label: name.to_string_lossy().into_owned(),
        type_label: type_label(kind, &name),
        name,
        kind,
        icon: None,
        size,
        modified,
        regular,
        link,
        depth: 0,
    };
    let executable = target.is_some_and(|stat| {
        Mode::from_raw_mode(stat.st_mode).intersects(Mode::XUSR | Mode::XGRP | Mode::XOTH)
    });
    if regular
        && executable
        && let Some(kind) = executable_kind(&dir, entry.name.as_os_str())
    {
        entry.kind = kind;
        entry.type_label = type_label(kind, &entry.name);
    }
    entry
}

/// What is in the Trash of `home`, unsorted: each item by its name there,
/// shown as what it was called, a shortcut as its app as [`list`] shows
/// it.
fn list_trash(home: &Path, icon_dirs: &[PathBuf]) -> io::Result<Vec<Entry>> {
    let files = trash::files_dir(home);
    Ok(trash::list_trash(home)?
        .into_iter()
        .map(|item| {
            let shown = item
                .original
                .file_name()
                .map_or_else(|| item.name.clone(), OsStr::to_owned);
            let path = files.join(&item.name);
            Entry {
                name: item.name.clone(),
                ..entry_at(shown, &path).with_shortcut(&path, icon_dirs)
            }
        })
        .collect())
}

/// The item called `name` at `path`; a link is shown as what it points at.
fn entry_at(name: OsString, path: &Path) -> Entry {
    let own = fs::symlink_metadata(path).ok();
    let metadata = if own.as_ref().is_some_and(Metadata::is_symlink) {
        fs::metadata(path).ok()
    } else {
        own.clone()
    };
    let regular = own.as_ref().is_some_and(Metadata::is_file);
    let mut entry = Entry {
        link: own.is_some_and(|own| own.is_symlink()),
        ..Entry::new(name, regular, metadata.as_ref())
    };
    let executable = metadata
        .as_ref()
        .is_some_and(|metadata| metadata.permissions().mode() & EXECUTABLE != 0);
    if regular
        && executable
        && let Some(kind) = executable_kind(CWD, path)
    {
        entry.kind = kind;
        entry.type_label = type_label(kind, &entry.name);
    }
    entry
}

/// What the Properties card shows of an item, on the desktop and in
/// Files alike, read from its folder without following it when it is a
/// link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Properties {
    /// Its name.
    pub name: String,
    /// What it is, as Files' Type column says, or "Link".
    pub kind: String,
    /// The folder it is in.
    pub location: String,
    /// A file's size, or how many items a folder holds.
    pub size: String,
    /// When it last changed, on the zone's clocks it was read for.
    pub modified: String,
    /// Who may read, write and run it, as `rwxr-xr-x`.
    pub permissions: String,
}

impl Properties {
    /// The item `name` in the folder `dir`, which is at `location`, with
    /// when it changed on `zone`'s clocks; a folder that can't be listed
    /// has its size unknown.
    ///
    /// # Errors
    ///
    /// When it isn't there.
    pub(crate) fn read(
        dir: impl AsFd,
        name: &OsStr,
        location: &Path,
        zone: &TimeZone,
    ) -> io::Result<Self> {
        let stat = statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let bytes = size_label(u64::try_from(stat.st_size).unwrap_or(0));
        let (kind, size) = match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => (
                "Folder".to_owned(),
                folder_size(&dir, name).unwrap_or_else(|_| UNKNOWN_SIZE.to_owned()),
            ),
            FileType::Symlink => ("Link".to_owned(), bytes),
            FileType::RegularFile => (type_label(Kind::of(name), name), bytes),
            _ => ("Special file".to_owned(), bytes),
        };
        Ok(Self {
            name: name.to_string_lossy().into_owned(),
            kind,
            location: location.to_string_lossy().into_owned(),
            size,
            modified: date_time_label(zone.wall_seconds(stat.st_mtime)),
            permissions: permissions(Mode::from_raw_mode(stat.st_mode)),
        })
    }

    /// Its rows, each a label and its value, in the card's order.
    #[must_use]
    pub fn rows(&self) -> [(&'static str, String); 6] {
        [
            ("Name", self.name.clone()),
            ("Type", self.kind.clone()),
            ("Location", self.location.clone()),
            ("Size", self.size.clone()),
            ("Modified", self.modified.clone()),
            ("Permissions", self.permissions.clone()),
        ]
    }
}

/// How many items the folder `name` in `dir` holds: "12 items".
fn folder_size(dir: impl AsFd, name: &OsStr) -> io::Result<String> {
    let folder = open_dir(dir, name)?;
    let count = Dir::read_from(&folder)?
        .filter(|entry| {
            entry
                .as_ref()
                .is_ok_and(|entry| !matches!(entry.file_name().to_bytes(), b"." | b".."))
        })
        .take(MAX_COUNTED + 1)
        .count();
    Ok(if count > MAX_COUNTED {
        format!("More than {MAX_COUNTED} items")
    } else {
        items(count)
    })
}

/// `mode`'s permission bits as `ls` shows them: `rwxr-xr-x`.
fn permissions(mode: Mode) -> String {
    [
        (Mode::RUSR, 'r'),
        (Mode::WUSR, 'w'),
        (Mode::XUSR, 'x'),
        (Mode::RGRP, 'r'),
        (Mode::WGRP, 'w'),
        (Mode::XGRP, 'x'),
        (Mode::ROTH, 'r'),
        (Mode::WOTH, 'w'),
        (Mode::XOTH, 'x'),
    ]
    .into_iter()
    .map(|(bit, letter)| if mode.contains(bit) { letter } else { '-' })
    .collect()
}

/// A column the list sorts by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Column {
    Name,
    Modified,
    Type,
    Size,
}

/// Sorts `entries` by `column`: folders first either way, then by the
/// column, `descending` or not, unknown times last, ties by name.
fn sort(entries: &mut [Entry], column: Column, descending: bool) {
    entries.sort_by(|a, b| {
        let by_column = match column {
            Column::Name => {
                let order = natural(&a.label, &b.label);
                if descending { order.reverse() } else { order }
            }
            Column::Modified => match (a.modified, b.modified) {
                (Some(a), Some(b)) => {
                    let order = a.cmp(&b);
                    if descending { order.reverse() } else { order }
                }
                (a, b) => b.is_some().cmp(&a.is_some()),
            },
            Column::Type => {
                let order = a
                    .type_label
                    .to_lowercase()
                    .cmp(&b.type_label.to_lowercase());
                if descending { order.reverse() } else { order }
            }
            Column::Size => {
                let order = a.size.cmp(&b.size);
                if descending { order.reverse() } else { order }
            }
        };
        b.is_folder()
            .cmp(&a.is_folder())
            .then(by_column)
            .then_with(|| natural(&a.label, &b.label))
            .then_with(|| a.name.cmp(&b.name))
    });
}

/// `entries`, each folder opened in place followed by what it holds, each
/// level sorted as [`sort`] sorts; what is in a folder not among them is
/// left out.
pub(crate) fn arrange(entries: Vec<Entry>, column: Column, descending: bool) -> Vec<Entry> {
    let mut levels: HashMap<PathBuf, Vec<Entry>> = HashMap::new();
    let count = entries.len();
    for entry in entries {
        levels
            .entry(entry.parent().to_path_buf())
            .or_default()
            .push(entry);
    }
    for level in levels.values_mut() {
        sort(level, column, descending);
    }
    let mut arranged = Vec::with_capacity(count);
    place(&mut levels, Path::new(""), &mut arranged);
    arranged
}

/// Puts the level of `parent` from `levels` in `arranged`, each folder's
/// own after it. Each level is taken once, so it ends however names nest,
/// and it goes as deep as the names do: [`MAX_DEPTH`] at most in Files.
fn place(levels: &mut HashMap<PathBuf, Vec<Entry>>, parent: &Path, arranged: &mut Vec<Entry>) {
    let Some(level) = levels.remove(parent) else {
        return;
    };
    for entry in level {
        let name = PathBuf::from(&entry.name);
        arranged.push(entry);
        place(levels, &name, arranged);
    }
}

/// Names in the order people expect: ignoring case, with runs of digits
/// compared as numbers, so "file 9" comes before "file 10"; equal names
/// differing only in case or leading zeros fall back to their bytes.
pub(crate) fn natural(a: &str, b: &str) -> Ordering {
    let (mut left, mut right) = (a.chars().peekable(), b.chars().peekable());
    loop {
        let order = match (left.peek(), right.peek()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let (x, y) = (digits(&mut left), digits(&mut right));
                let (x, y) = (x.trim_start_matches('0'), y.trim_start_matches('0'));
                x.len().cmp(&y.len()).then_with(|| x.cmp(y))
            }
            (Some(&x), Some(&y)) => {
                left.next();
                right.next();
                x.to_lowercase().cmp(y.to_lowercase())
            }
        };
        if order.is_ne() {
            return order;
        }
    }
}

/// The run of digits at the start of `chars`, taken from it.
fn digits(chars: &mut Peekable<Chars<'_>>) -> String {
    let mut run = String::new();
    while let Some(digit) = chars.next_if(char::is_ascii_digit) {
        run.push(digit);
    }
    run
}

/// A file size as people read it, in decimal units: "0 bytes", "1.2 KB",
/// "48 KB", "4.8 MB", with one decimal below 10.
pub(crate) fn size_label(bytes: u64) -> String {
    match bytes {
        1 => return "1 byte".to_owned(),
        0..1000 => return format!("{bytes} bytes"),
        _ => {}
    }
    #[expect(clippy::cast_precision_loss, reason = "a label shows three digits")]
    let mut value = bytes as f64 / 1000.0;
    for (index, unit) in UNITS.iter().enumerate() {
        let tenths = (value * 10.0).round();
        if tenths < 100.0 {
            return format!("{:.1} {unit}", tenths / 10.0);
        }
        let whole = value.round();
        if whole < 1000.0 || index == UNITS.len() - 1 {
            return format!("{whole:.0} {unit}");
        }
        value /= 1000.0;
    }
    String::new()
}

/// When a file changed, from `now`: "Just now", "5 min ago", "3 hr ago",
/// "2 days ago", then its date on `zone`'s clocks.
pub(crate) fn modified_label(modified: SystemTime, now: SystemTime, zone: &TimeZone) -> String {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    if let Ok(age) = now.duration_since(modified) {
        let age = age.as_secs();
        match age {
            0..MINUTE => return "Just now".to_owned(),
            MINUTE..HOUR => return format!("{} min ago", age / MINUTE),
            HOUR..DAY => return format!("{} hr ago", age / HOUR),
            _ if age < 2 * DAY => return "1 day ago".to_owned(),
            _ if age < 7 * DAY => return format!("{} days ago", age / DAY),
            _ => {}
        }
    }
    let seconds = match modified.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_secs()).unwrap_or(i64::MAX),
        Err(before) => -i64::try_from(before.duration().as_secs()).unwrap_or(i64::MAX),
    };
    date_label(zone.wall_seconds(seconds))
}

/// The date `seconds` after 1970 began, in UTC: "12 Mar 2026".
fn date_label(seconds: i64) -> String {
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let month = MONTHS
        .get(usize::try_from(month - 1).unwrap_or(0))
        .unwrap_or(&MONTHS[0]);
    format!("{day} {month} {year}")
}

/// The date and time `seconds` after 1970 began, in UTC, as the taskbar
/// clock shows it: "12 Mar 2026, 14:05".
pub(crate) fn date_time_label(seconds: i64) -> String {
    let minutes = seconds.rem_euclid(86_400) / 60;
    format!(
        "{}, {:02}:{:02}",
        date_label(seconds),
        minutes / 60,
        minutes % 60
    )
}

/// A path's last part, as a notice or a toast names it.
pub(crate) fn label(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// "1 item" or "3 items".
pub(crate) fn items(count: usize) -> String {
    if count == 1 {
        "1 item".to_owned()
    } else {
        format!("{count} items")
    }
}

/// The `n`th name to try for `name`: itself, then "report 2.pdf",
/// "report 3.pdf"... A folder's name, or one whose only dot leads it, is
/// numbered whole.
pub(crate) fn nth_name(name: &OsStr, n: u32, folder: bool) -> OsString {
    if n <= 1 {
        return name.to_owned();
    }
    let bytes = name.as_bytes();
    let split = match bytes.iter().rposition(|&byte| byte == b'.') {
        Some(dot) if dot > 0 && !folder => dot,
        _ => bytes.len(),
    };
    let (stem, extension) = bytes.split_at(split);
    let mut numbered = stem.to_vec();
    numbered.extend_from_slice(format!(" {n}").as_bytes());
    numbered.extend_from_slice(extension);
    OsString::from_vec(numbered)
}

/// Runs `create` on the first free name for `name` in `dir`: `create` fails
/// with `AlreadyExists` on a taken name, so nothing is ever overwritten,
/// even by something made in between. Returns the path it made.
fn claim(
    dir: &Path,
    name: &OsStr,
    folder: bool,
    mut create: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<PathBuf> {
    for n in 1..=MAX_NAME_ATTEMPTS {
        let path = dir.join(nth_name(name, n, folder));
        match create(&path) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            made => return made.map(|()| path),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// Makes a new folder in `dir`, numbered if "New folder" is taken.
fn new_folder(dir: &Path) -> io::Result<PathBuf> {
    claim(dir, OsStr::new("New folder"), true, |path| {
        fs::create_dir(path)
    })
}

/// Makes a new empty file in `dir`, numbered if `name` is taken: never
/// over anything, a link included.
pub(crate) fn new_file_named(dir: &Path, name: &OsStr) -> io::Result<PathBuf> {
    claim(dir, name, false, |path| {
        rustix::fs::open(
            path,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o644),
        )
        .map(drop)
        .map_err(io::Error::from)
    })
}

/// Makes a new empty text file in `dir`, numbered if "Untitled.txt" is
/// taken: never over anything, a link included.
pub(crate) fn new_text_file(dir: &Path) -> io::Result<PathBuf> {
    new_file_named(dir, OsStr::new(UNTITLED))
}

/// Whether `dir` is `from` itself or inside it, resolving symlinks so an
/// aliased destination can never recurse into the source folder.
fn is_into_itself(from: &Path, dir: &Path) -> bool {
    let Ok(from) = fs::canonicalize(from) else {
        return false;
    };
    let Ok(dir) = fs::canonicalize(dir) else {
        return false;
    };
    dir.starts_with(from)
}

/// Copies `from` into `dir` under a free name; returns the copy's path.
fn copy_into(from: &Path, dir: &Path) -> io::Result<PathBuf> {
    let name = from.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let folder = fs::symlink_metadata(from)?.is_dir();
    if folder && is_into_itself(from, dir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "can't place a folder inside itself",
        ));
    }
    claim(dir, name, folder, |to| copy_tree(from, to))
}

/// Copies `from` to the new path `to`: folders and their contents, files
/// with their permissions, and links as links. Any other kind of file, such
/// as a socket or FIFO, fails the whole copy, so a move never removes what
/// it couldn't copy.
fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(from)?;
    let kind = metadata.file_type();
    if kind.is_dir() {
        fs::create_dir(to)?;
        let copied = (|| -> io::Result<()> {
            for item in fs::read_dir(from)? {
                let item = item?;
                copy_tree(&item.path(), &to.join(item.file_name()))?;
            }
            Ok(())
        })();
        if let Err(error) = copied {
            let _ = fs::remove_dir_all(to);
            return Err(error);
        }
    } else if kind.is_file() {
        let mut source = File::open(from)?;
        let mut copy = File::options().write(true).create_new(true).open(to)?;
        let copied = io::copy(&mut source, &mut copy)
            .and_then(|_| copy.set_permissions(metadata.permissions()));
        drop(copy);
        if let Err(error) = copied {
            let _ = fs::remove_file(to);
            return Err(error);
        }
    } else if kind.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(from)?, to)?;
    } else {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "can't copy a special file",
        ));
    }
    Ok(())
}

/// Moves `from` into `dir` under a free name; returns its new path.
/// Across file systems it is copied, then removed.
fn move_into(from: &Path, dir: &Path) -> io::Result<PathBuf> {
    let name = from.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    move_into_as(from, dir, name)
}

/// Moves `from` into `dir` as `name`, numbered if taken, never over
/// anything; returns where it went.
fn move_into_as(from: &Path, dir: &Path, name: &OsStr) -> io::Result<PathBuf> {
    let folder = fs::symlink_metadata(from)?.is_dir();
    if folder && is_into_itself(from, dir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "can't place a folder inside itself",
        ));
    }
    claim(dir, name, folder, |to| match rename(from, to) {
        Err(error) if error.raw_os_error() == Some(Errno::XDEV.raw_os_error()) => {
            copy_tree(from, to)?;
            remove(from)
        }
        moved => moved,
    })
}

/// Renames `from` to `to`, failing with `AlreadyExists` rather than
/// replacing what is there.
fn rename(from: &Path, to: &Path) -> io::Result<()> {
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(io::Error::from)
}

/// Deletes `path` for good: a folder with all it holds, anything else,
/// links included, alone.
fn remove(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn sizes_read_in_decimal_units() {
        let cases = [
            (0, "0 bytes"),
            (1, "1 byte"),
            (999, "999 bytes"),
            (1_200, "1.2 KB"),
            (9_960, "10 KB"),
            (48_000, "48 KB"),
            (999_999, "1.0 MB"),
            (4_800_000, "4.8 MB"),
            (u64::MAX, "18 EB"),
        ];
        for (bytes, label) in cases {
            assert_eq!(size_label(bytes), label, "{bytes}");
        }
    }

    #[test]
    fn times_read_as_an_age_then_a_date() {
        let now = UNIX_EPOCH + Duration::from_secs(1_773_300_001);
        let utc = TimeZone::default();
        let ago = |seconds| modified_label(now - Duration::from_secs(seconds), now, &utc);
        assert_eq!(ago(5), "Just now");
        assert_eq!(ago(5 * 60), "5 min ago");
        assert_eq!(ago(3 * 3600 + 59), "3 hr ago");
        assert_eq!(ago(86_400 + 7), "1 day ago");
        assert_eq!(ago(6 * 86_400), "6 days ago");
        assert_eq!(ago(30 * 86_400), "10 Feb 2026");
        let tomorrow = now + Duration::from_hours(24);
        assert_eq!(
            modified_label(tomorrow, now, &utc),
            "13 Mar 2026",
            "a future time"
        );
        assert_eq!(modified_label(UNIX_EPOCH, now, &utc), "1 Jan 1970");
        // An hour west of UTC, the first second of 1970 was in 1969.
        let west = TimeZone::load("", Some(-60));
        assert_eq!(modified_label(UNIX_EPOCH, now, &west), "31 Dec 1969");
        assert_eq!(date_time_label(west.wall_seconds(0)), "31 Dec 1969, 23:00");
        let leap = UNIX_EPOCH + Duration::from_secs(951_782_401);
        assert_eq!(modified_label(leap, now, &utc), "29 Feb 2000");
        let before = UNIX_EPOCH - Duration::from_secs(1);
        assert_eq!(modified_label(before, now, &utc), "31 Dec 1969");
    }

    #[test]
    fn names_sort_naturally() {
        let mut names = [
            "file 10.txt",
            "File 9.txt",
            "file 009.txt",
            "a",
            "B",
            "file 9.txt",
            "Ärger",
            "z",
        ];
        names.sort_by(|a, b| natural(a, b));
        assert_eq!(
            names,
            [
                "a",
                "B",
                "File 9.txt",
                "file 009.txt",
                "file 9.txt",
                "file 10.txt",
                "z",
                "Ärger"
            ]
        );
    }

    #[test]
    fn taken_names_are_numbered_before_the_extension() {
        let nth = |name: &str, n, folder| nth_name(OsStr::new(name), n, folder);
        assert_eq!(nth("a.txt", 1, false), "a.txt");
        assert_eq!(nth("a.txt", 2, false), "a 2.txt");
        assert_eq!(nth("backup.tar.gz", 3, false), "backup.tar 3.gz");
        assert_eq!(nth(".bashrc", 2, false), ".bashrc 2");
        assert_eq!(nth("Reports.v2", 2, true), "Reports.v2 2");
        assert_eq!(nth("README", 2, false), "README 2");
    }

    #[test]
    fn kinds_and_types_follow_the_extension() {
        let entry = |name: &str| Entry::new(name.into(), true, None);
        assert_eq!(entry("Shot.PNG").kind, Kind::Image);
        assert_eq!(entry("Shot.PNG").type_label, "PNG image");
        assert_eq!(entry("Q4.pdf").type_label, "PDF document");
        assert_eq!(entry("notes.md").type_label, "MD document");
        assert_eq!(entry("deploy.rs").type_label, "RS file");
        assert_eq!(entry("backup.tar.gz").type_label, "TAR.GZ archive");
        assert_eq!(entry("logs.gz").type_label, "GZ archive");
        assert_eq!(entry("tool_1.0_arm64.deb").kind, Kind::Package);
        assert_eq!(entry("tool_1.0_arm64.deb").type_label, "Debian package");
        assert_eq!(entry("Makefile").type_label, "File");
        assert_eq!(entry(".profile").type_label, "File");
        assert!(entry(".profile").hidden());
    }

    #[test]
    fn an_executable_is_a_program_or_a_shared_library_by_what_it_holds() {
        use crate::elf::testing::image;
        let dir = std::env::temp_dir().join(format!("hotseat-kinds-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        let file = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            fs::write(&path, bytes).expect("writes");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("mode");
            entry_at(name.into(), &path)
        };
        let program = file("tool", &image(true, false, 3, &[6, 3, 1], 0));
        assert_eq!(program.kind, Kind::Program);
        assert_eq!(program.type_label, "Program");
        let library = file("libssl3.so", &image(true, false, 3, &[1, 1, 2], 0));
        assert_eq!(library.kind, Kind::SharedLibrary);
        assert_eq!(library.type_label, "Shared library");
        assert_eq!(file("run", b"#!/bin/sh\n").kind, Kind::Program);
        assert_eq!(file("notes.txt", b"plain words").kind, Kind::Text);
        fs::remove_dir_all(&dir).expect("cleans up");
    }

    #[test]
    fn sorting_by_modified_keeps_folders_first_and_unknown_times_last_by_name() {
        let earlier = UNIX_EPOCH + Duration::from_secs(100);
        let later = UNIX_EPOCH + Duration::from_secs(200);
        let item = |name: &str, is_folder: bool, modified: Option<SystemTime>| Entry {
            kind: if is_folder { Kind::Folder } else { Kind::File },
            modified,
            ..Entry::new(name.into(), !is_folder, None)
        };
        let mut entries = vec![
            item("b_broken", false, None),
            item("a_broken", false, None),
            item("older.txt", false, Some(earlier)),
            item("newer.txt", false, Some(later)),
            item("no_time_dir", true, None),
            item("dir", true, Some(earlier)),
        ];
        sort(&mut entries, Column::Modified, true);
        let names: Vec<&str> = entries.iter().map(|entry| entry.label.as_str()).collect();
        assert_eq!(
            names,
            [
                "dir",
                "no_time_dir",
                "newer.txt",
                "older.txt",
                "a_broken",
                "b_broken"
            ]
        );
    }

    #[test]
    fn folders_opened_in_place_hold_their_own_sorted_under_them() {
        let item = |name: &str, folder: bool| Entry {
            kind: if folder { Kind::Folder } else { Kind::File },
            label: Path::new(name)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            depth: Path::new(name).components().count() - 1,
            ..Entry::new(name.into(), !folder, None)
        };
        let entries = vec![
            item("b.txt", false),
            item("Docs/z.md", false),
            item("Docs", true),
            item("a.txt", false),
            item("Docs/Old/x.md", false),
            item("Docs/Old", true),
            item("Docs/a.md", false),
            item("Gone/orphan.md", false),
            item("Art", true),
        ];
        let names: Vec<String> = arrange(entries, Column::Name, false)
            .iter()
            .map(|entry| entry.name.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                "Art",
                "Docs",
                "Docs/Old",
                "Docs/Old/x.md",
                "Docs/a.md",
                "Docs/z.md",
                "a.txt",
                "b.txt"
            ]
        );
    }

    #[test]
    fn copy_and_move_refuse_symlink_aliased_folder_into_itself() {
        let root = std::env::temp_dir().join(format!("hotseat-files-loop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let folder = root.join("folder");
        fs::create_dir_all(&folder).expect("folder");
        let link = root.join("alias");
        std::os::unix::fs::symlink(&folder, &link).expect("symlink");
        assert!(copy_into(&folder, &link).is_err());
        assert!(move_into(&folder, &link).is_err());
        fs::remove_dir_all(&root).expect("cleans up");
    }

    #[test]
    fn a_folder_holding_a_special_file_is_never_copied_in_part() {
        let root = std::env::temp_dir().join(format!("hotseat-copy-fifo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let source = root.join("source");
        fs::create_dir_all(&source).expect("source");
        fs::write(source.join("a.txt"), "a").expect("file");
        let made = std::process::Command::new("mkfifo")
            .arg(source.join("pipe"))
            .status()
            .expect("mkfifo runs");
        assert!(made.success());
        let target = root.join("target");
        fs::create_dir_all(&target).expect("target");

        let error = copy_tree(&source, &target.join("source")).expect_err("a FIFO");
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(copy_into(&source, &target).is_err());
        // Nothing half-copied, and the source, which a move across file
        // systems removes only once copied, whole.
        assert_eq!(fs::read_dir(&target).expect("target").count(), 0);
        assert!(source.join("pipe").exists() && source.join("a.txt").exists());
        fs::remove_dir_all(&root).expect("cleans up");
    }

    #[test]
    fn copy_tree_keeps_existing_targets_and_cleans_up_partial_copies() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("hotseat-copy-clean-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let src_file = root.join("src.txt");
        let existing = root.join("existing.txt");
        fs::create_dir_all(&root).expect("root");
        fs::write(&src_file, "new").expect("src");
        fs::write(&existing, "keep").expect("existing");
        let error = copy_tree(&src_file, &existing).expect_err("already exists");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&existing).expect("still there"), "keep");

        // A folder copy that fails on an unreadable child cleans up the created
        // destination directory instead of leaving a partial copy behind.
        let src_dir = root.join("src_dir");
        let locked = src_dir.join("locked.txt");
        fs::create_dir_all(&src_dir).expect("src_dir");
        fs::write(src_dir.join("ok.txt"), "ok").expect("ok");
        fs::write(&locked, "secret").expect("locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod");
        let dst_dir = root.join("dst_dir");
        let copied = copy_tree(&src_dir, &dst_dir);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).expect("restore");
        if copied.is_err() {
            assert!(!dst_dir.exists(), "partial copy cleaned up");
        }
        fs::remove_dir_all(&root).expect("cleans up");
    }

    #[test]
    fn programs_use_generic_program_icon_and_main_bundle_executable_gets_bundle_icon() {
        use std::os::unix::fs::PermissionsExt;

        assert_eq!(Kind::Program.app_icon(), Some(AppIcon::Program));

        let root =
            std::env::temp_dir().join(format!("hotseat-bundle-files-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let bundle = root.join("Downloads/mybrowser");
        let icons = bundle.join("browser/chrome/icons/default");
        fs::create_dir_all(&icons).expect("mkdir");
        // Write a tiny valid 16x16 PNG.
        let pixmap = tiny_skia::Pixmap::new(16, 16).expect("pixmap");
        fs::write(
            icons.join("default16.png"),
            pixmap.encode_png().expect("png"),
        )
        .expect("writes");
        for exe in ["mybrowser", "mybrowser-bin", "updater"] {
            let path = bundle.join(exe);
            fs::write(&path, b"#!/bin/sh\n").expect("writes");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let mut entries = list(&bundle, &[]).expect("lists");
        attach_bundle_icons(&bundle, &root, &mut entries);
        let icon_of = |name: &str| {
            entries
                .iter()
                .find(|entry| entry.name == name)
                .expect("entry")
                .icon
                .as_ref()
        };
        assert!(matches!(icon_of("mybrowser"), Some(AppIcon::Image(_))));
        assert!(icon_of("mybrowser-bin").is_none());
        assert!(icon_of("updater").is_none());
        fs::remove_dir_all(&root).expect("cleans up");
    }
}
