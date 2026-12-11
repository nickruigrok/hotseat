//! The built-in Files app (`hotseat-guest files`): the Seat user's folders
//! listed, sorted and searched, with files opened in the browser, handed
//! to the person's computer, and copied, moved, renamed, moved to the
//! Trash and deleted. It runs as the apps' user, so it can reach only what
//! that user can.

mod view;

use std::cmp::Ordering;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata};
use std::io;
use std::iter::Peekable;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::str::Chars;
use std::time::{SystemTime, UNIX_EPOCH};

use std::os::fd::AsFd;

use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, RenameFlags, renameat_with, statat};
use rustix::io::Errno;
use rustix::process::geteuid;
use thiserror::Error;

pub use view::FilesView;

use crate::apps;
use crate::files::open_dir;
use crate::shell_ipc::{self, ShellClient, ShellRequest};
use crate::trash;
use crate::ui::icons::{AppIcon, Glyph};
use crate::ui::window::{self, WindowError};

/// The window's size when it opens.
pub const WINDOW_SIZE: (u32, u32) = (920, 600);
/// How many numbered names are tried for a copy before giving up.
pub(crate) const MAX_NAME_ATTEMPTS: u32 = 1000;
/// What a new text file is called, numbered when taken.
pub(crate) const UNTITLED: &str = "Untitled.txt";
/// The most items counted in a folder for its properties: a huge folder
/// says it holds more rather than stall whoever asked.
const MAX_COUNTED: usize = 10_000;
/// What a size no one knows shows as: a folder's in the list, or one that
/// can't be listed.
const UNKNOWN_SIZE: &str = "\u{2014}";
/// Extensions, lowercased, by the kind of file they name.
const IMAGES: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "avif", "heic", "ico", "tif", "tiff",
];
const TEXTS: &[&str] = &[
    "txt", "md", "markdown", "rtf", "csv", "tsv", "log", "doc", "docx", "odt",
];
const CODE: &[&str] = &[
    "rs", "py", "js", "mjs", "cjs", "ts", "tsx", "jsx", "json", "toml", "yaml", "yml", "html",
    "htm", "css", "scss", "sh", "bash", "zsh", "c", "h", "cc", "cpp", "hpp", "go", "java", "kt",
    "rb", "php", "swift", "sql", "xml", "lua",
];
const ARCHIVES: &[&str] = &["zip", "tar", "gz", "tgz", "bz2", "xz", "zst", "7z", "rar"];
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
/// files folder, and runs it until it is closed.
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
    let view = view.with_client(client);
    window::run(view, WINDOW_SIZE)?;
    Ok(())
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
    File,
}

impl Kind {
    /// A file's kind by its extension, ignoring case.
    pub(crate) fn of(name: &OsStr) -> Self {
        let Some(extension) = extension(name) else {
            return Self::File;
        };
        let is = |list: &[&str]| list.contains(&extension.as_str());
        if is(IMAGES) {
            Self::Image
        } else if extension == "pdf" {
            Self::Pdf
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

    /// The glyph it is drawn with.
    pub(crate) const fn glyph(self) -> Glyph {
        match self {
            Self::Folder => Glyph::Folder,
            Self::Image => Glyph::Image,
            Self::Pdf => Glyph::Pdf,
            Self::Text => Glyph::Text,
            Self::Code => Glyph::Code,
            Self::Archive => Glyph::Archive,
            Self::File => Glyph::File,
        }
    }
}

/// What an item of `kind` called `name` is, as the Type column says:
/// "Folder", "File", "PNG image", "PDF document" and the like.
fn type_label(kind: Kind, name: &OsStr) -> String {
    match (kind, extension(name)) {
        (Kind::Folder, _) => "Folder".to_owned(),
        (_, None) => "File".to_owned(),
        (kind, Some(extension)) => {
            let noun = match kind {
                Kind::Image => "image",
                Kind::Pdf | Kind::Text => "document",
                Kind::Archive => "archive",
                _ => "file",
            };
            format!("{} {noun}", extension.to_uppercase())
        }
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
struct Entry {
    name: OsString,
    /// The name as shown: lossy where it isn't UTF-8, or the app's name
    /// for a shortcut.
    label: String,
    kind: Kind,
    /// "Folder", "File", "PNG image", "Application" and the like.
    type_label: String,
    /// A shortcut's app's icon, drawn in place of its kind's glyph.
    icon: Option<AppIcon>,
    /// A file's size; none for a folder or a broken link.
    size: Option<u64>,
    modified: Option<SystemTime>,
    /// Whether it is itself a regular file, not a link to one.
    regular: bool,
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
        }
    }

    const fn is_folder(&self) -> bool {
        matches!(self.kind, Kind::Folder)
    }

    fn hidden(&self) -> bool {
        self.name.as_bytes().starts_with(b".")
    }
}

/// The items in `dir`, unsorted. A link is shown as what it points at,
/// and a shortcut the user owns as its app, its icon found in `icon_dirs`,
/// read as the desktop reads it ([`apps::read_shortcut`]).
fn list(dir: &Path, icon_dirs: &[PathBuf]) -> io::Result<Vec<Entry>> {
    let owner = Some(geteuid().as_raw());
    let mut entries = Vec::new();
    for item in fs::read_dir(dir)? {
        let Ok(item) = item else {
            continue;
        };
        let path = item.path();
        let mut entry = entry_at(item.file_name(), &path);
        if entry.regular
            && let (Some(app), _) =
                apps::read_shortcut(CWD, &path, icon_dirs, OsStr::new(""), owner)
        {
            entry.icon = Some(AppIcon::for_app(&app));
            entry.label = app.name;
            "Application".clone_into(&mut entry.type_label);
        }
        entries.push(entry);
    }
    Ok(entries)
}

/// What is in the Trash of `home`, unsorted: each item by its name there,
/// shown as what it was called.
fn list_trash(home: &Path) -> io::Result<Vec<Entry>> {
    let files = trash::files_dir(home);
    Ok(trash::list_trash(home)?
        .into_iter()
        .map(|item| {
            let shown = item
                .original
                .file_name()
                .map_or_else(|| item.name.clone(), OsStr::to_owned);
            Entry {
                name: item.name.clone(),
                ..entry_at(shown, &files.join(&item.name))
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
    let regular = own.is_some_and(|own| own.is_file());
    Entry::new(name, regular, metadata.as_ref())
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
    /// When it last changed, in UTC.
    pub modified: String,
    /// Who may read, write and run it, as `rwxr-xr-x`.
    pub permissions: String,
}

impl Properties {
    /// The item `name` in the folder `dir`, which is at `location`; a
    /// folder that can't be listed has its size unknown.
    ///
    /// # Errors
    ///
    /// When it isn't there.
    pub(crate) fn read(dir: impl AsFd, name: &OsStr, location: &Path) -> io::Result<Self> {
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
            modified: date_time_label(stat.st_mtime),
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
enum Column {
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
fn size_label(bytes: u64) -> String {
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
/// "2 days ago", then its date in UTC, as the Seat has no time zone.
fn modified_label(modified: SystemTime, now: SystemTime) -> String {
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
    date_label(seconds)
}

/// The date `seconds` after 1970 began, in UTC: "12 Mar 2026".
fn date_label(seconds: i64) -> String {
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let month = MONTHS
        .get(usize::try_from(month - 1).unwrap_or(0))
        .unwrap_or(&MONTHS[0]);
    format!("{day} {month} {year}")
}

/// The date and time `seconds` after 1970 began, in UTC as the taskbar
/// clock shows it: "12 Mar 2026, 14:05".
fn date_time_label(seconds: i64) -> String {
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

/// The proleptic Gregorian date `days` after 1 January 1970, as year,
/// month and day (Howard Hinnant's `civil_from_days`).
pub(crate) const fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days.saturating_add(719_468);
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + if month <= 2 { 1 } else { 0 };
    (year, month, day)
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

/// Makes a new empty text file in `dir`, numbered if "Untitled.txt" is
/// taken: never over anything, a link included.
fn new_text_file(dir: &Path) -> io::Result<PathBuf> {
    claim(dir, OsStr::new(UNTITLED), false, |path| {
        rustix::fs::open(
            path,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o644),
        )
        .map(drop)
        .map_err(io::Error::from)
    })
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
        let ago = |seconds| modified_label(now - Duration::from_secs(seconds), now);
        assert_eq!(ago(5), "Just now");
        assert_eq!(ago(5 * 60), "5 min ago");
        assert_eq!(ago(3 * 3600 + 59), "3 hr ago");
        assert_eq!(ago(86_400 + 7), "1 day ago");
        assert_eq!(ago(6 * 86_400), "6 days ago");
        assert_eq!(ago(30 * 86_400), "10 Feb 2026");
        let tomorrow = now + Duration::from_hours(24);
        assert_eq!(
            modified_label(tomorrow, now),
            "13 Mar 2026",
            "a future time"
        );
        assert_eq!(modified_label(UNIX_EPOCH, now), "1 Jan 1970");
        let leap = UNIX_EPOCH + Duration::from_secs(951_782_401);
        assert_eq!(modified_label(leap, now), "29 Feb 2000");
        let before = UNIX_EPOCH - Duration::from_secs(1);
        assert_eq!(modified_label(before, now), "31 Dec 1969");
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
        assert_eq!(entry("backup.tar.gz").type_label, "GZ archive");
        assert_eq!(entry("Makefile").type_label, "File");
        assert_eq!(entry(".profile").type_label, "File");
        assert!(entry(".profile").hidden());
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
}
