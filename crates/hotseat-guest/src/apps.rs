//! The apps the Start menu offers: the Seat image's desktop entries, read
//! as the [Desktop Entry Specification] has them.
//!
//! An entry's `Exec` becomes a program and its arguments, unquoted as the
//! specification says, and is never handed to a shell. The browser the
//! Seat is configured with is marked, so the menu starts it with the
//! Seat's own flags; when no entry names it, one is made up for it, so the
//! menu always offers it.
//!
//! An entry's `Icon` is looked up as a PNG, SVG, WebP, JPEG or ICO file in
//! the `hicolor` theme and `pixmaps`, as the [Icon Theme Specification]
//! orders them, then in a few other installed themes, and kept small; an
//! app without one gets a drawn tile instead.
//!
//! An entry's `MimeType` says which files it opens, and its `Exec` takes
//! the file ([`AppEntry::command_for_file`]); [`crate::mime`] picks the
//! apps for a file. `NoDisplay` entries are kept for that, out of the
//! Start menu; `Hidden` ones are as if deleted.
//!
//! What root in the app container installs lands in the system
//! directories' writable layers on the data disk, which the guest, in its
//! own mount namespace, reads beside the image's directories. Root there,
//! like the apps' user in their home, may have put a link anywhere, so
//! neither is trusted ([`Trust`]): nothing below them is reached through a
//! symbolic link, and the layers' whiteouts hide the image's entries the
//! container deleted, as they do in its own view.
//!
//! [Icon Theme Specification]: https://specifications.freedesktop.org/icon-theme-spec/latest/
//! [Desktop Entry Specification]: https://specifications.freedesktop.org/desktop-entry-spec/latest/

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, RawMode, Stat, fstat, openat, readlinkat, statat,
};
use serde::{Deserialize, Serialize};
use tiny_skia::Pixmap;

use crate::init::{DATA_DIR, DATA_LAYERS};
use crate::mime::{self, MimeApps};

/// The programs apps find, and nothing from the guest's own environment.
pub(crate) const APP_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
/// The largest desktop entry read; a bigger file is no desktop entry.
const MAX_ENTRY_LEN: u64 = 64 * 1024;
/// Where an entry's own keys are.
const ENTRY_GROUP: &str = "[Desktop Entry]";
/// The id of the browser's made-up entry.
const BROWSER_ID: &str = "hotseat-browser";
/// Browsers built from Chromium, which take the same flags, by file name.
const CHROMIUM_FAMILY: &[&str] = &[
    "chromium",
    "chromium-browser",
    "google-chrome",
    "google-chrome-stable",
    "google-chrome-beta",
    "google-chrome-unstable",
];
/// Chromium's own names, for the browser's made-up entry.
const CHROMIUM_NAMES: &[&str] = &["chromium", "chromium-browser"];
/// The most directory entries looked at, in all directories together: the
/// user's own directory is theirs to fill, and the Seat boots past it.
const MAX_SCANNED: usize = 2048;
/// The deepest subdirectory walked inside an applications directory.
const MAX_DEPTH: usize = 8;
/// The most apps read from desktop entries; the browser's made-up entry
/// may come on top.
const MAX_APPS: usize = 512;
/// Any of the execute bits.
const EXECUTABLE: u32 = 0o111;
/// The largest icon file read, and the widest and tallest icon decoded:
/// the image's header is checked before it is decoded, so a small file
/// never inflates into a huge image.
const MAX_ICON_BYTES: u64 = 2 * 1024 * 1024;
const MAX_ICON_SIDE: u32 = 1024;
/// The `hicolor` sizes looked in, the one nearest the icons' drawn sizes
/// on a 2x screen first, then the larger ones, a drawing, the smaller
/// ones, `0x0` (used by some packaged apps), and a one-color drawing last.
const ICON_SIZES: &[&str] = &[
    "128x128",
    "256x256",
    "512x512",
    "1024x1024",
    "scalable",
    "64x64",
    "48x48",
    "32x32",
    "0x0",
    "symbolic",
];
/// What an icon file may be, by its extension, in the order each
/// directory is looked in.
const ICON_EXTENSIONS: &[&str] = &["png", "svg", "webp", "jpg", "jpeg", "ico"];
/// Where in another icon theme an app's icon is looked for when no
/// `hicolor` one is found, both layouts themes use; and how many of the
/// installed themes, by name, are looked in, of how many listed.
const THEME_APPS: &[&str] = &[
    "128x128/apps",
    "256x256/apps",
    "512x512/apps",
    "1024x1024/apps",
    "scalable/apps",
    "64x64/apps",
    "48x48/apps",
    "0x0/apps",
    "apps/128",
    "apps/256",
    "apps/512",
    "apps/1024",
    "apps/scalable",
    "apps/64",
    "apps/48",
];
const MAX_THEMES: usize = 16;
const MAX_THEMES_LISTED: usize = 256;
/// The most entries read from any single portable bundle directory.
const MAX_BUNDLE_DIR_ENTRIES: usize = 64;
/// Container package roots under which an installed desktop entry or
/// symlinked theme icon may safely name an absolute icon file (resolved
/// through the writable overlay layers and read with `O_NOFOLLOW` and
/// `OTHER_READ`).
const PACKAGE_ICON_ROOTS: &[&str] = &[
    "/usr/share/icons",
    "/usr/share/pixmaps",
    "/usr/local/share/icons",
    "/usr/local/share/pixmaps",
    "/usr/lib",
    "/opt",
];
/// What every PNG file starts with, and its first chunk's type.
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const PNG_HEADER: &[u8] = b"IHDR";
/// The most elements an SVG icon may draw, its groups among them: an
/// app's icon is a few dozen shapes, and a bigger drawing is no icon.
const MAX_SVG_NODES: usize = 4096;

/// One app the Start menu offers, or that opens files.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppEntry {
    /// The desktop file's name without `.desktop`, unique among the apps.
    pub id: String,
    /// Where its desktop entry was read from; none for one made up, or
    /// read from elsewhere, such as a shortcut.
    pub entry: Option<PathBuf>,
    /// The name shown.
    pub name: String,
    /// What it is, shown under the name and searched.
    pub comment: Option<String>,
    /// The program, run directly.
    pub program: OsString,
    /// Its arguments.
    pub args: Vec<OsString>,
    /// Whether it is the Seat's browser, started with the Seat's flags
    /// instead of `args`.
    pub is_browser: bool,
    /// Its own icon, from its entry's `Icon`, at most
    /// [`crate::ui::icons::STORED_ICON`] pixels on a side.
    pub icon: Option<Arc<Pixmap>>,
    /// Its entry's `Icon` as written, so a shortcut to it names the same.
    pub icon_name: Option<String>,
    /// The MIME types its entry's `MimeType` says it opens, lowercase,
    /// each once ([`mime::parse_mime_types`]).
    pub mime_types: Vec<String>,
    /// Its entry's `Exec`, unescaped, its field codes kept for
    /// [`AppEntry::command_for_file`]; `None` for the browser's made-up
    /// entry.
    pub exec_template: Option<String>,
    /// Whether its entry says `NoDisplay`: the Start menu leaves it out,
    /// and it still opens the files it handles.
    pub no_display: bool,
    /// Its entry's `StartupWMClass`: the app id or `WM_CLASS` its windows
    /// have where that isn't its desktop file id.
    pub startup_wm_class: Option<String>,
}

impl AppEntry {
    /// The program and arguments that open the file at `path` in the app,
    /// never through a shell: its `Exec` with `%f` or `%F` as the path and
    /// `%u` or `%U` as its `file:` URI, each one argument, the first of
    /// them only; an `Exec` with none of them gets the path last. `None`
    /// when the file would take the program's place.
    #[must_use]
    pub fn command_for_file(&self, path: &Path) -> Option<(OsString, Vec<OsString>)> {
        let (mut command, takes_file) = match &self.exec_template {
            Some(exec) => expand_exec(exec, &self.name, Some(path))?,
            None => (
                std::iter::once(self.program.clone())
                    .chain(self.args.iter().cloned())
                    .collect(),
                false,
            ),
        };
        if *command.first()? != self.program {
            return None;
        }
        if !takes_file {
            command.push(path.as_os_str().to_owned());
        }
        let mut command = command.into_iter();
        let program = command.next()?;
        Some((program, command.collect()))
    }
}

/// Where the system directories' writable layers are on the data disk.
fn layers_root() -> PathBuf {
    Path::new(DATA_DIR).join(DATA_LAYERS)
}

/// The writable layers, when the Seat has a data disk to keep them on:
/// a real directory, no link.
fn layers() -> Option<PathBuf> {
    let root = layers_root();
    std::fs::symlink_metadata(&root)
        .is_ok_and(|metadata| metadata.is_dir())
        .then_some(root)
}

/// The system's data directories, most important first: `/usr/local/share`
/// and `/usr/share`, each after its writable layer's, as the app
/// container's merged view orders them.
fn system_data_dirs() -> Vec<PathBuf> {
    data_dirs_under(layers().as_deref())
}

/// [`system_data_dirs`] with the writable layers at `layers`, if any.
fn data_dirs_under(layers: Option<&Path>) -> Vec<PathBuf> {
    let usr = layers.map(|layers| layers.join("usr/upper"));
    let mut dirs = Vec::new();
    for (layer, system) in [("local/share", "/usr/local/share"), ("share", "/usr/share")] {
        dirs.extend(usr.as_ref().map(|usr| usr.join(layer)));
        dirs.push(PathBuf::from(system));
    }
    dirs
}

/// The system's configuration directories, most important first:
/// `/etc/xdg` after its writable layer's.
pub(crate) fn system_config_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = layers()
        .map(|layers| layers.join("etc/upper/xdg"))
        .into_iter()
        .collect();
    dirs.push(PathBuf::from("/etc/xdg"));
    dirs
}

/// Where desktop entries are, most important first: the user's own, then
/// the system's, as the XDG Base Directory specification orders them,
/// with what the app container installed ahead of the image's.
#[must_use]
pub fn default_dirs(home: &Path) -> Vec<PathBuf> {
    applications_dirs(home, system_data_dirs())
}

/// The applications directories of `home` and of the system's `shares`.
fn applications_dirs(home: &Path, shares: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut dirs = vec![home.join(".local/share/applications")];
    dirs.extend(shares.into_iter().map(|share| share.join("applications")));
    dirs
}

/// Where apps' icons are, most important first: the `hicolor` theme's
/// app icons by size, its scalable ones, then `pixmaps`, in the user's own
/// data directory, then the system's ([`default_dirs`]).
#[must_use]
pub fn default_icon_dirs(home: &Path) -> Vec<PathBuf> {
    icon_dirs(home, system_data_dirs())
}

/// The icon directories of `home` and of the system's `shares`.
fn icon_dirs(home: &Path, shares: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for share in std::iter::once(home.join(".local/share")).chain(shares) {
        for size in ICON_SIZES {
            dirs.push(share.join("icons/hicolor").join(size).join("apps"));
        }
        // `/usr/local/share/pixmaps` is no standard place.
        if !share.ends_with("local/share") {
            dirs.push(share.join("pixmaps"));
        }
    }
    dirs
}

/// How a directory is opened on the way to what is read: never through a
/// link.
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
/// How a file is opened to be read: without waiting on a FIFO or taking a
/// terminal.
const FILE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY)
    .union(OFlags::CLOEXEC);
/// The permission bits another user needs to search a directory, to list
/// and search it, and to read a file.
const OTHER_SEARCH: RawMode = 0o001;
const OTHER_LIST: RawMode = 0o005;
const OTHER_READ: RawMode = 0o004;

/// Which of the places apps are read from the guest, as root, may trust,
/// and how it reads the rest.
///
/// What is below an untrusted root, the apps' user's home or the writable
/// layers the app container's root fills, may hold a link to anywhere, so
/// it is reached one part at a time from that root, each part opened
/// refusing a link, and read from the directory it was found in: nothing
/// swapped in on the way leads elsewhere. An entry there never has its
/// `TryExec` probed; an absolute `Icon` is allowed only inside the Seat
/// image's or installed packages' icon roots ([`PACKAGE_ICON_ROOTS`]),
/// read without following untrusted links and enforcing world/owner read
/// permissions. The Seat image's own directories are read-only, so a link
/// in them, as its packages make, is followed.
#[derive(Debug, Clone, Default)]
pub struct Trust {
    /// The roots below which nothing is trusted, absolute.
    untrusted: Vec<PathBuf>,
    /// The Seat image's own icons ([`system_icon_roots`]): trusted even
    /// below an untrusted root, and where an untrusted entry's absolute
    /// `Icon` may be.
    icons: Vec<PathBuf>,
    /// The user whose permissions what is below them is read with, as the
    /// root guest would otherwise read what that user may not.
    owner_uid: Option<u32>,
    /// When `true` and `owner_uid` is `None`, require world (`other`)
    /// permission bits so the root compositor never reads `0600`/`0700`
    /// private files under package or bundle roots on an untrusted entry's
    /// behalf.
    require_other: bool,
    /// Optional overlay layers root (`0o700` on a live Seat); when an
    /// untrusted root lies under `layers` (such as `layers/usr/upper` or
    /// `layers/opt/upper`), walking from `layers` to that upperdir uses
    /// `O_NOFOLLOW` without requiring `other` search on `layers` itself.
    layers_root: Option<PathBuf>,
}

impl Trust {
    /// Trusts everything but what is below each of `untrusted`.
    #[must_use]
    pub fn new(untrusted: Vec<PathBuf>) -> Self {
        Self {
            untrusted,
            icons: system_icon_roots(),
            owner_uid: None,
            require_other: false,
            layers_root: None,
        }
    }

    /// Trusts nothing but the image's own icons ([`system_icon_roots`]),
    /// and reads only what `owner_uid` may, as for a desktop shortcut the
    /// apps' user made: its icon is the app's, by its name or its path.
    fn nothing(owner_uid: Option<u32>) -> Self {
        Self {
            untrusted: vec![PathBuf::from("/")],
            icons: system_icon_roots(),
            owner_uid,
            require_other: false,
            layers_root: None,
        }
    }

    /// Confined trust for reading package/bundle icons on behalf of
    /// untrusted desktop entries, shortcuts, or Wayland clients:
    /// - Enforces `O_NOFOLLOW` on `home`, `layers/{usr,opt}/upper`, `/usr`,
    ///   and `/opt` (preserving read-only image icon symlinks only when
    ///   `allow_image_symlinks` is `true`).
    /// - Enforces `owner_uid` or world (`other`) permission bits below the
    ///   upperdir/root boundary, never failing on a `0o700` `layers` parent.
    fn for_package_icons(
        home: Option<&Path>,
        layers: Option<&Path>,
        owner_uid: Option<u32>,
        allow_image_symlinks: bool,
    ) -> Self {
        let mut untrusted = Vec::new();
        if let Some(home) = home
            && home != Path::new("/")
        {
            untrusted.push(home.to_path_buf());
        }
        if let Some(root) = layers {
            untrusted.push(root.join("usr/upper"));
            untrusted.push(root.join("opt/upper"));
            untrusted.push(root.to_path_buf());
        }
        untrusted.push(PathBuf::from("/usr"));
        untrusted.push(PathBuf::from("/opt"));
        Self {
            untrusted,
            icons: if allow_image_symlinks {
                system_icon_roots()
            } else {
                Vec::new()
            },
            owner_uid,
            require_other: owner_uid.is_none(),
            layers_root: layers.map(Path::to_path_buf),
        }
    }

    /// The untrusted root `path` is below, if any (longest prefix wins so
    /// `layers/usr/upper` is chosen over `layers` or `/`).
    fn root(&self, path: &Path) -> Option<&Path> {
        self.untrusted
            .iter()
            .filter(|root| root.is_absolute() && path.starts_with(root))
            .max_by_key(|root| root.as_os_str().len())
            .map(PathBuf::as_path)
    }

    /// Opens an untrusted `root` with `O_NOFOLLOW`: when `root` sits below
    /// `self.layers_root` (such as `layers/usr/upper`), walks from
    /// `layers_root` with `O_NOFOLLOW` before `owner_uid`/`other` checks
    /// apply so a `0o700` `layers_root` does not block container-visible
    /// `0o755` upperdirs.
    fn open_untrusted_root(&self, root: &Path) -> Option<OwnedFd> {
        if let Some(layers) = &self.layers_root
            && let Ok(rel) = root.strip_prefix(layers)
            && !rel.as_os_str().is_empty()
        {
            let mut at = rustix::fs::open(layers, DIR_FLAGS, Mode::empty()).ok()?;
            for part in rel.components() {
                let Component::Normal(name) = part else {
                    return None;
                };
                at = openat(&at, name, DIR_FLAGS, Mode::empty()).ok()?;
            }
            return Some(at);
        }
        rustix::fs::open(root, DIR_FLAGS, Mode::empty()).ok()
    }

    /// Whether `path` is the Seat image's own: absolute, below no
    /// untrusted root.
    fn trusts(&self, path: &Path) -> bool {
        path.is_absolute() && (self.is_image_icon(path) || self.root(path).is_none())
    }

    /// Whether `path` is in the Seat image's own icons.
    fn is_image_icon(&self, path: &Path) -> bool {
        self.icons.iter().any(|root| path.starts_with(root))
    }

    /// The directory `dir`, open: below an untrusted root, reached from it,
    /// itself no link, without a link on the way and, for
    /// [`Trust::owner_uid`] or [`Trust::require_other`], as allowed;
    /// elsewhere by its path.
    fn open_dir(&self, dir: &Path) -> Option<OwnedFd> {
        if self.trusts(dir) {
            return rustix::fs::open(dir, DIR_FLAGS.difference(OFlags::NOFOLLOW), Mode::empty())
                .ok();
        }
        let root = self.root(dir)?;
        let below = dir.strip_prefix(root).ok()?;
        let root = self.open_untrusted_root(root)?;
        let dir = if below.as_os_str().is_empty() {
            root
        } else {
            self.walk(&root, below, DIR_FLAGS)?
        };
        self.may(&dir, OTHER_LIST).then_some(dir)
    }

    /// `rel` below the directory open as `from`, its last part opened with
    /// `flags` and every directory on the way refusing a link, as
    /// [`Trust::owner_uid`] or [`Trust::require_other`] may search it.
    fn walk(&self, from: &OwnedFd, rel: &Path, flags: OFlags) -> Option<OwnedFd> {
        let mut at: Option<OwnedFd> = None;
        let mut parts = rel.components().peekable();
        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return None;
            };
            let dir = at.as_ref().unwrap_or(from);
            if !self.may(dir, OTHER_SEARCH) {
                return None;
            }
            let flags = if parts.peek().is_some() {
                DIR_FLAGS
            } else {
                flags
            };
            at = Some(openat(dir, name, flags, Mode::empty()).ok()?);
        }
        at
    }

    /// Whether [`Trust::owner_uid`] owns what is open as `fd`, or (when
    /// `owner_uid` is set or `require_other` is enabled) the `other`
    /// permission bits allow access.
    fn may(&self, fd: &OwnedFd, other: RawMode) -> bool {
        if let Some(uid) = self.owner_uid {
            fstat(fd).is_ok_and(|stat| stat.st_uid == uid || stat.st_mode & other == other)
        } else if self.require_other {
            fstat(fd).is_ok_and(|stat| stat.st_mode & other == other)
        } else {
            true
        }
    }

    /// The bytes of the regular file `rel` below the directory open as
    /// `dir`, `trusted` or not, when it holds at most `max`: a link is
    /// followed only as its last part, in a `trusted` directory.
    fn read_at(&self, dir: &OwnedFd, rel: &Path, trusted: bool, max: u64) -> Option<Vec<u8>> {
        let flags = if trusted {
            FILE_FLAGS
        } else {
            FILE_FLAGS | OFlags::NOFOLLOW
        };
        let fd = self.walk(dir, rel, flags)?;
        if !self.may(&fd, OTHER_READ) {
            return None;
        }
        read_limited(File::from(fd), max)
    }

    /// The bytes of the regular file at `path`, when it holds at most
    /// `max`, read as [`Trust`] says.
    fn read(&self, path: &Path, max: u64) -> Option<Vec<u8>> {
        let (dir, name) = (path.parent()?, path.file_name()?);
        self.read_at(&self.open_dir(dir)?, Path::new(name), self.trusts(dir), max)
    }

    /// The text at `path`, when it is a UTF-8 regular file of at most
    /// `max` bytes.
    pub(crate) fn read_text(&self, path: &Path, max: u64) -> Option<String> {
        String::from_utf8(self.read(path, max)?).ok()
    }
}

/// How an app the person may remove goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Removal {
    /// Their own entry, at this path in the home, goes to the Trash.
    Entry(PathBuf),
    /// A package the app container's root installed, whose entry is at
    /// this path as the app container sees it: hidden while in the Trash,
    /// and uninstalled once deleted from it.
    Package(PathBuf),
}

/// How the app whose entry is at `entry` may be removed: one in `home`'s
/// own applications is the person's; one the app container's root
/// installed, in the writable `layers`, is a package's, unless the image,
/// under `image`, has the same entry, which the layer only changed. Every
/// other is the Seat image's own, and stays.
fn removal(entry: &Path, home: &Path, layers: Option<&Path>, image: &Path) -> Option<Removal> {
    if entry.starts_with(home.join(".local/share/applications")) {
        return Some(Removal::Entry(entry.to_owned()));
    }
    let upper = layers?.join("usr/upper");
    [
        ("local/share/applications", "usr/local/share/applications"),
        ("share/applications", "usr/share/applications"),
    ]
    .into_iter()
    .find_map(|(layer, system)| {
        let rel = entry.strip_prefix(upper.join(layer)).ok()?;
        let changed = std::fs::symlink_metadata(image.join(system).join(rel)).is_ok();
        (!changed).then(|| Removal::Package(Path::new("/").join(system).join(rel)))
    })
}

/// The Seat image's own icons, which an icon a shortcut names may be read
/// from: `icons` and `pixmaps` in the system's data directories, below
/// no writable layer.
fn system_icon_roots() -> Vec<PathBuf> {
    data_dirs_under(None)
        .into_iter()
        .flat_map(|share| [share.join("icons"), share.join("pixmaps")])
        .collect()
}

/// Where the apps and the files they open are read from: desktop entries,
/// icons, `mimeapps.list` files and `mime.types` tables, each most
/// important first.
#[derive(Debug, Clone, Default)]
pub struct AppSources {
    /// The apps' user's home, whose `.config/mimeapps.list` a default the
    /// person picks is written to ([`mime::set_default_application`]).
    pub home: PathBuf,
    /// Applications directories ([`default_dirs`]).
    pub dirs: Vec<PathBuf>,
    /// Icon directories ([`default_icon_dirs`]).
    pub icon_dirs: Vec<PathBuf>,
    /// The program the Seat starts as its browser.
    pub browser: OsString,
    /// `mimeapps.list` files ([`mime::mimeapps_paths`]).
    pub mimeapps: Vec<PathBuf>,
    /// `mime.types` tables ([`mime::default_mime_types_paths`]).
    pub mime_types: Vec<PathBuf>,
}

impl AppSources {
    /// What the guest trusts of them: neither the apps' user's home nor
    /// the writable layers the app container's root fills.
    #[must_use]
    pub fn trust(&self) -> Trust {
        Trust::new(vec![layers_root(), self.home.clone()])
    }

    /// The apps ([`discover_apps`]) and their associations
    /// ([`MimeApps::load`]).
    #[must_use]
    pub fn load(&self) -> (Vec<AppEntry>, MimeApps) {
        let trust = self.trust();
        (
            self.apps(),
            MimeApps::load(&self.mimeapps, &trust).with_mime_types(&self.mime_types, &trust),
        )
    }

    /// The icon a window's app names, by its name in the icon themes, as
    /// an untrusted entry's `Icon` is looked up: no path.
    #[must_use]
    pub fn icon_named(&self, name: &str) -> Option<Arc<Pixmap>> {
        if Path::new(name).is_absolute() {
            return None;
        }
        find_icon(name, &self.icon_dirs, false, &self.trust())
    }

    /// The apps ([`discover_apps`]), with their icons: those the Start
    /// menu shows and those that only open files, marked.
    #[must_use]
    pub fn apps(&self) -> Vec<AppEntry> {
        discover_apps(&self.dirs, &self.icon_dirs, &self.browser, &self.trust())
    }

    /// The app the Start menu shows whose desktop file id is `id`, as it
    /// would start it: read again, without its icon, so an app installed
    /// or removed since is known as it is now. One whose entry says
    /// `NoDisplay` is none.
    #[must_use]
    pub fn find(&self, id: &str) -> Option<AppEntry> {
        discover_apps(&self.dirs, &[], &self.browser, &self.trust())
            .into_iter()
            .find(|app| app.id == id && !app.no_display)
    }

    /// How the app `id` names may be removed, by where its entry is
    /// ([`Removal`]); none for one of the Seat image's own.
    #[must_use]
    pub fn removal(&self, id: &str) -> Option<Removal> {
        self.removal_in(&self.dirs, id)
    }

    /// The entry, as the app container sees it, of the package the app
    /// container's root installed that the app `id` names is: found with
    /// what the person's own home holds left out, as hiding it there
    /// ([`crate::app_trash`]) shadows it.
    #[must_use]
    pub fn package_entry(&self, id: &str) -> Option<PathBuf> {
        let system: Vec<PathBuf> = self
            .dirs
            .iter()
            .filter(|dir| !dir.starts_with(&self.home))
            .cloned()
            .collect();
        match self.removal_in(&system, id)? {
            Removal::Package(entry) => Some(entry),
            Removal::Entry(_) => None,
        }
    }

    /// How the app `id` names, as `dirs` have it, may be removed.
    fn removal_in(&self, dirs: &[PathBuf], id: &str) -> Option<Removal> {
        let app = discover_apps(dirs, &[], &self.browser, &self.trust())
            .into_iter()
            .find(|app| app.id == id)?;
        removal(
            app.entry.as_deref()?,
            &self.home,
            layers().as_deref(),
            Path::new("/"),
        )
    }

    /// The places to watch for the apps or what opens which file to
    /// change ([`crate::watch`]): the applications directories and the
    /// folders in them, walked as [`discover_apps`] walks them, the icon
    /// directories, and the `mimeapps.list` and `mime.types` files.
    /// No folder in them is found through an untrusted link ([`Trust`]),
    /// and the watch follows no link on the way to any of them.
    #[must_use]
    pub fn watched(&self) -> Vec<PathBuf> {
        let trust = self.trust();
        let mut places: Vec<PathBuf> = self
            .dirs
            .iter()
            .chain(&self.icon_dirs)
            .chain(&self.mimeapps)
            .chain(&self.mime_types)
            .cloned()
            .collect();
        let mut scanned = 0;
        for dir in &self.dirs {
            if let Some(dir_fd) = trust.open_dir(dir) {
                collect_folders(&dir_fd, dir, 0, &mut scanned, &mut places);
            }
        }
        // Watch `hicolor` and `icons` roots plus any discovered unlisted
        // `<w>x<h>` size folders (and their `apps/` subdirectories) when
        // `icon_dirs` has `hicolor`, so creating new size folders or
        // replacing icons inside unlisted sizes triggers a reload.
        let mut push_unique = |path: PathBuf| {
            if !places.contains(&path) {
                places.push(path);
            }
        };
        for dir in &self.icon_dirs {
            if dir.ends_with("hicolor/scalable/apps") {
                for depth in [2, 3] {
                    if let Some(root) = dir.ancestors().nth(depth)
                        && !root.as_os_str().is_empty()
                    {
                        push_unique(root.to_path_buf());
                    }
                }
                if let Some(hicolor) = dir.ancestors().nth(2)
                    && !hicolor.as_os_str().is_empty()
                {
                    for size in other_hicolor_sizes(hicolor, &trust) {
                        let size_dir = hicolor.join(&size);
                        let apps_dir = size_dir.join("apps");
                        if trust.open_dir(&size_dir).is_some() {
                            push_unique(size_dir);
                        }
                        if trust.open_dir(&apps_dir).is_some() {
                            push_unique(apps_dir);
                        }
                    }
                }
            }
        }
        places
    }
}

/// Collects the folders inside `dir`, open as `dir_fd`, to [`MAX_DEPTH`]
/// and within [`MAX_SCANNED`] names, as [`collect_entries`] walks them:
/// never through a link.
fn collect_folders(
    dir_fd: &OwnedFd,
    dir: &Path,
    depth: usize,
    scanned: &mut usize,
    found: &mut Vec<PathBuf>,
) {
    if depth >= MAX_DEPTH {
        return;
    }
    let Ok(entries) = Dir::read_from(dir_fd) else {
        return;
    };
    let mut names = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let raw = entry.file_name();
        if matches!(raw.to_bytes(), b"." | b"..") {
            continue;
        }
        if *scanned >= MAX_SCANNED {
            break;
        }
        *scanned += 1;
        let is_dir = statat(dir_fd, raw, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Directory);
        if is_dir && let Ok(name) = raw.to_str() {
            names.push(name.to_owned());
        }
    }
    names.sort();
    for name in names {
        if let Ok(sub_fd) = openat(dir_fd, name.as_str(), DIR_FLAGS, Mode::empty()) {
            let sub = dir.join(&name);
            found.push(sub.clone());
            collect_folders(&sub_fd, &sub, depth + 1, scanned, found);
        }
    }
}

/// The apps in `dirs`, most important first: an entry in an earlier
/// directory hides one by the same name in a later one, as does a
/// whiteout. The browser comes first, the rest by name; `NoDisplay` ones
/// are among them, marked. Their icons are looked up in `icon_dirs`
/// ([`default_icon_dirs`]). `browser` is the program the Seat starts as
/// its browser; when no entry names it, it gets one of its own.
///
/// What `trust` doesn't trust is read as it says: an entry there, whose
/// programs and icon files may be the app container's or written by the
/// apps' user, never has its `TryExec` probed and an absolute `Icon` is
/// allowed only inside the Seat image's or installed packages' icon roots
/// ([`PACKAGE_ICON_ROOTS`]).
#[must_use]
pub fn discover_apps(
    dirs: &[PathBuf],
    icon_dirs: &[PathBuf],
    browser: &OsStr,
    trust: &Trust,
) -> Vec<AppEntry> {
    let mut seen = HashSet::new();
    let mut apps = Vec::new();
    let mut scanned = 0;
    for dir in dirs {
        let Some(dir_fd) = trust.open_dir(dir) else {
            continue;
        };
        let trusted = trust.trusts(dir);
        let mut found = Vec::new();
        collect_entries(&dir_fd, Path::new(""), trusted, 0, &mut scanned, &mut found);
        found.sort();
        for (id, path) in found {
            if apps.len() == MAX_APPS {
                break;
            }
            // Hidden, deleted or not, the first entry by a desktop file id
            // decides it.
            if !seen.insert(id.clone()) {
                continue;
            }
            let entry = path.as_ref().map(|path| dir.join(path));
            let Some(text) = path
                .and_then(|path| trust.read_at(&dir_fd, &path, trusted, MAX_ENTRY_LEN))
                .and_then(|bytes| String::from_utf8(bytes).ok())
            else {
                continue;
            };
            if let Some(app) = parse_entry_inner(&id, &text, icon_dirs, browser, trusted, trust) {
                apps.push(AppEntry { entry, ..app });
            }
        }
        if scanned == MAX_SCANNED {
            tracing::warn!(dir = %dir.display(), "too many desktop entries; the rest are left out");
            break;
        }
    }
    if !apps.iter().any(|app| app.is_browser) && !browser.is_empty() {
        apps.push(browser_entry(browser, icon_dirs, trust));
    }
    apps.sort_by_cached_key(|app| (!app.is_browser, app.name.to_lowercase()));
    apps
}

/// Walks the directory open as `dir`, at `rel` in the applications
/// directory, up to [`MAX_DEPTH`] and [`MAX_SCANNED`], collecting
/// `(desktop_id, rel_path)` pairs of regular files, and `(desktop_id,
/// None)` for an overlay whiteout, which hides the entry it deleted. A
/// link to a directory is never walked, so cycles cannot loop and no link
/// leads elsewhere; a link to an entry is kept only in a `trusted`
/// directory, the image's own.
fn collect_entries(
    dir: &OwnedFd,
    rel: &Path,
    trusted: bool,
    depth: usize,
    scanned: &mut usize,
    found: &mut Vec<(String, Option<PathBuf>)>,
) {
    let Ok(entries) = Dir::read_from(dir) else {
        return;
    };
    let mut subdirs = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let raw = entry.file_name();
        if matches!(raw.to_bytes(), b"." | b"..") {
            continue;
        }
        if *scanned >= MAX_SCANNED {
            return;
        }
        *scanned += 1;
        let Ok(name) = raw.to_str() else {
            continue;
        };
        let Ok(stat) = statat(dir, raw, AtFlags::SYMLINK_NOFOLLOW) else {
            continue;
        };
        let path = rel.join(name);
        let kind = FileType::from_raw_mode(stat.st_mode);
        if kind == FileType::Directory {
            if depth < MAX_DEPTH {
                subdirs.push(name.to_owned());
            }
            continue;
        }
        let Some(id) = desktop_id(&path) else {
            continue;
        };
        match kind {
            FileType::RegularFile => found.push((id, Some(path))),
            FileType::Symlink if trusted => found.push((id, Some(path))),
            FileType::CharacterDevice if stat.st_rdev == 0 => found.push((id, None)),
            _ => {}
        }
    }
    subdirs.sort();
    for name in subdirs {
        if *scanned >= MAX_SCANNED {
            return;
        }
        if let Ok(subdir) = openat(dir, name.as_str(), DIR_FLAGS, Mode::empty()) {
            collect_entries(&subdir, &rel.join(name), trusted, depth + 1, scanned, found);
        }
    }
}

/// The `FreeDesktop` file id of the entry at `rel` in its applications
/// directory: the path with `.desktop` stripped and `/` replaced by `-`
/// (e.g., `vendor/editor.desktop` becomes `vendor-editor`).
fn desktop_id(rel: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for component in rel.components() {
        let Component::Normal(part) = component else {
            return None;
        };
        parts.push(part.to_str()?);
    }
    let last = parts.last_mut()?;
    *last = last.strip_suffix(".desktop")?;
    if last.is_empty() {
        return None;
    }
    Some(parts.join("-"))
}

/// The text of the desktop entry open as `file`, when it is a small UTF-8
/// regular file.
pub(crate) fn read_entry_file(file: File) -> Option<String> {
    String::from_utf8(read_limited(file, MAX_ENTRY_LEN)?).ok()
}

/// The bytes of `file`, when it is a regular file holding at most `max`.
pub(crate) fn read_limited(file: File, max: u64) -> Option<Vec<u8>> {
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes).ok()?;
    u64::try_from(bytes.len())
        .is_ok_and(|len| len <= max)
        .then_some(bytes)
}

/// The icon an entry's `Icon` value names: an icon's name, with or without
/// its extension, looked up in each of `icon_dirs` in turn as each of
/// [`ICON_EXTENSIONS`], then any other `hicolor` size folder, then a few
/// other icon themes beside `hicolor` ([`find_theme_icon`]); or an
/// absolute path to such a file, for a `trusted` entry anywhere and for
/// another in the Seat image's or installed packages' icon roots
/// ([`PACKAGE_ICON_ROOTS`], resolved through the writable overlay layers).
/// Each is read as `trust` says. A name with a `/` in it is no name.
fn find_icon(
    icon: &str,
    icon_dirs: &[PathBuf],
    trusted: bool,
    trust: &Trust,
) -> Option<Arc<Pixmap>> {
    find_icon_with_layers(icon, icon_dirs, trusted, trust, layers().as_deref())
}

fn find_icon_with_layers(
    icon: &str,
    icon_dirs: &[PathBuf],
    trusted: bool,
    trust: &Trust,
    layers: Option<&Path>,
) -> Option<Arc<Pixmap>> {
    let path = Path::new(icon);
    if path.is_absolute() {
        return find_absolute_icon(path, trusted, trust, layers);
    }
    let name = strip_icon_extension(icon);
    if name.is_empty() || name.starts_with('.') || name.contains('/') {
        return None;
    }
    icon_dirs
        .iter()
        .find_map(|dir| icon_in(dir, name, trust, layers))
        .or_else(|| find_hicolor_other_sizes(name, icon_dirs, trust, layers))
        .or_else(|| find_theme_icon(name, icon_dirs, trust, layers))
}

/// Strips a trailing known icon extension (case-insensitively) from `icon`.
fn strip_icon_extension(icon: &str) -> &str {
    let Some((stem, ext)) = icon.rsplit_once('.') else {
        return icon;
    };
    if is_icon_extension(ext) { stem } else { icon }
}

/// Whether `ext` is one of [`ICON_EXTENSIONS`], ignoring ASCII case.
fn is_icon_extension(ext: &str) -> bool {
    ICON_EXTENSIONS
        .iter()
        .any(|known| ext.eq_ignore_ascii_case(known))
}

/// Whether `path` is an absolute path containing only plain normal
/// segments (no `.`, `..`, or prefixes).
fn is_plain_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
}

/// Whether `path` is a plain absolute path under [`PACKAGE_ICON_ROOTS`].
fn is_package_icon_path(path: &Path) -> bool {
    is_plain_absolute(path)
        && PACKAGE_ICON_ROOTS
            .iter()
            .any(|root| path.starts_with(Path::new(root)))
}

/// Translates a logical container path under `/usr` or `/opt` into its
/// writable overlay upper path (if `layers` is present) followed by the
/// read-only image path.
fn container_paths(path: &Path, layers: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(2);
    if let Some(root) = layers {
        for (prefix, layer) in [("/usr", "usr/upper"), ("/opt", "opt/upper")] {
            if let Ok(rel) = path.strip_prefix(prefix) {
                paths.push(root.join(layer).join(rel));
                break;
            }
        }
    }
    paths.push(path.to_path_buf());
    paths
}

/// The logical container path (`/usr/...` or `/opt/...`) corresponding to
/// `dir`, whether `dir` is inside `layers`' upper directory or on `/`.
fn logical_container_path(dir: &Path, layers: Option<&Path>) -> Option<PathBuf> {
    if let Some(root) = layers {
        for (layer, prefix) in [("usr/upper", "/usr"), ("opt/upper", "/opt")] {
            if let Ok(rel) = dir.strip_prefix(root.join(layer)) {
                return Some(Path::new(prefix).join(rel));
            }
        }
    }
    if dir.starts_with("/usr") || dir.starts_with("/opt") {
        return Some(dir.to_path_buf());
    }
    None
}

/// Resolves a symlink `target` relative to an absolute `base` directory,
/// normalizing `.` and `..` without leaving `/`.
fn normalize_target(base: &Path, target: &Path) -> Option<PathBuf> {
    let joined = if target.is_absolute() {
        target.to_path_buf()
    } else {
        base.join(target)
    };
    let mut parts: Vec<OsString> = Vec::new();
    for component in joined.components() {
        match component {
            Component::RootDir => parts.clear(),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(part) => parts.push(part.to_os_string()),
            Component::Prefix(_) => return None,
        }
    }
    let mut out = PathBuf::from("/");
    for part in parts {
        out.push(part);
    }
    Some(out)
}

/// Follows a single symlink inside a package layer directory `dir` when
/// its target stays inside [`PACKAGE_ICON_ROOTS`] and names a known icon
/// extension.
fn resolve_package_symlink(
    dir: &Path,
    dir_fd: &OwnedFd,
    file: &str,
    layers: Option<&Path>,
) -> Option<PathBuf> {
    let logical_dir = logical_container_path(dir, layers)?;
    let raw = readlinkat(dir_fd, file, Vec::new()).ok()?;
    let target = Path::new(OsStr::from_bytes(raw.as_bytes()));
    let resolved = normalize_target(&logical_dir, target)?;
    let ext = resolved.extension().and_then(OsStr::to_str)?;
    (is_package_icon_path(&resolved) && is_icon_extension(ext)).then_some(resolved)
}

/// Reads an absolute `Icon=` path, resolving package-layer paths through
/// `layers` when present and allowing at most one symlink hop within
/// [`PACKAGE_ICON_ROOTS`].
fn find_absolute_icon(
    path: &Path,
    trusted: bool,
    trust: &Trust,
    layers: Option<&Path>,
) -> Option<Arc<Pixmap>> {
    if !is_plain_absolute(path) {
        return None;
    }
    let package = is_package_icon_path(path);
    let allowed = trusted || trust.is_image_icon(path) || package;
    if !allowed {
        return None;
    }
    let ext = path.extension().and_then(OsStr::to_str)?;
    if !is_icon_extension(ext) {
        return None;
    }
    if !trusted && package {
        let confined = Trust::for_package_icons(None, layers, trust.owner_uid, true);
        return read_icon_path(path, ext, &confined, layers, true);
    }
    read_icon_path(path, ext, trust, layers, true)
}

/// Reads and decodes the icon at `path` (trying `layers` upper first for
/// `/usr` and `/opt`), with optional single-hop symlink resolution inside
/// package roots.
fn read_icon_path(
    path: &Path,
    extension: &str,
    trust: &Trust,
    layers: Option<&Path>,
    allow_package_symlink: bool,
) -> Option<Arc<Pixmap>> {
    let candidates = if is_package_icon_path(path) {
        container_paths(path, layers)
    } else {
        vec![path.to_path_buf()]
    };
    for candidate in candidates {
        let (Some(dir), Some(file)) = (candidate.parent(), candidate.file_name()) else {
            continue;
        };
        let Some(fd) = trust.open_dir(dir) else {
            continue;
        };
        let dir_trusted = trust.trusts(dir);
        if let Some(bytes) = trust.read_at(&fd, Path::new(file), dir_trusted, MAX_ICON_BYTES)
            && let Some(icon) = decode_icon(&bytes, extension)
        {
            return Some(icon);
        }
        if allow_package_symlink
            && !dir_trusted
            && let Some(file_str) = file.to_str()
            && let Some(target) = resolve_package_symlink(dir, &fd, file_str, layers)
            && let Some(target_ext) = target.extension().and_then(OsStr::to_str)
        {
            // Never allow a second symlink hop anywhere (including `/usr/share/icons`).
            let confined = Trust::for_package_icons(None, layers, trust.owner_uid, false);
            if let Some(icon) = read_icon_path(&target, target_ext, &confined, layers, false) {
                return Some(icon);
            }
        }
    }
    None
}

/// The icon called `name` in `dir`, as the first of [`ICON_EXTENSIONS`]
/// there that decodes: a small regular file ([`decode_icon`]). The image's
/// icon themes link icons to where their packages keep them, and installed
/// package layers may link icons inside [`PACKAGE_ICON_ROOTS`], so at most
/// one such link is followed there and nowhere else `trust` doesn't trust.
fn icon_in(dir: &Path, name: &str, trust: &Trust, layers: Option<&Path>) -> Option<Arc<Pixmap>> {
    let fd = trust.open_dir(dir)?;
    let trusted = trust.trusts(dir);
    ICON_EXTENSIONS.iter().find_map(|extension| {
        let file = format!("{name}.{extension}");
        if let Some(bytes) = trust.read_at(&fd, Path::new(&file), trusted, MAX_ICON_BYTES)
            && let Some(icon) = decode_icon(&bytes, extension)
        {
            return Some(icon);
        }
        if !trusted
            && let Some(target) = resolve_package_symlink(dir, &fd, &file, layers)
            && let Some(target_ext) = target.extension().and_then(OsStr::to_str)
        {
            let confined = Trust::for_package_icons(None, layers, trust.owner_uid, false);
            return read_icon_path(&target, target_ext, &confined, layers, false);
        }
        None
    })
}

/// Unlisted square `<w>x<h>` size folder names inside `hicolor`, ordered
/// closest to [`crate::ui::icons::STORED_ICON`] first and capped at
/// [`MAX_THEMES`].
fn other_hicolor_sizes(hicolor: &Path, trust: &Trust) -> Vec<String> {
    let target = u32::try_from(crate::ui::icons::STORED_ICON).unwrap_or(128);
    let Some(dir_fd) = trust.open_dir(hicolor) else {
        return Vec::new();
    };
    let Ok(listed) = Dir::read_from(dir_fd) else {
        return Vec::new();
    };
    let mut sizes: Vec<(bool, u32, String)> = listed
        .filter_map(Result::ok)
        .take(MAX_THEMES_LISTED)
        .filter_map(|entry| {
            let raw = OsStr::from_bytes(entry.file_name().to_bytes()).to_str()?;
            if raw.starts_with('.') || ICON_SIZES.contains(&raw) {
                return None;
            }
            let (w, h) = raw.split_once('x')?;
            let width = w.parse::<u32>().ok().filter(|&v| v > 0)?;
            let height = h.parse::<u32>().ok().filter(|&v| v > 0)?;
            if width != height {
                return None;
            }
            Some((width < target, width.abs_diff(target), raw.to_owned()))
        })
        .collect();
    sizes.sort();
    sizes.truncate(MAX_THEMES);
    sizes.into_iter().map(|(_, _, size)| size).collect()
}

/// Any unlisted `hicolor` `<w>x<h>` size folder (such as `96x96` or
/// `192x192`) beside the standard [`ICON_SIZES`], ordered closest to
/// [`crate::ui::icons::STORED_ICON`] first and capped at [`MAX_THEMES`].
fn find_hicolor_other_sizes(
    name: &str,
    icon_dirs: &[PathBuf],
    trust: &Trust,
    layers: Option<&Path>,
) -> Option<Arc<Pixmap>> {
    let mut roots = icon_dirs
        .iter()
        .filter(|dir| dir.ends_with("hicolor/scalable/apps"))
        .filter_map(|dir| dir.ancestors().nth(2));
    roots.find_map(|hicolor| {
        other_hicolor_sizes(hicolor, trust)
            .into_iter()
            .find_map(|size| icon_in(&hicolor.join(size).join("apps"), name, trust, layers))
    })
}

/// The icon called `name` in the other icon themes installed beside the
/// `hicolor` ones in `icon_dirs`, by their names, at most [`MAX_THEMES`]
/// of each, in their app folders ([`THEME_APPS`]).
fn find_theme_icon(
    name: &str,
    icon_dirs: &[PathBuf],
    trust: &Trust,
    layers: Option<&Path>,
) -> Option<Arc<Pixmap>> {
    let mut roots = icon_dirs
        .iter()
        .filter(|dir| dir.ends_with("hicolor/scalable/apps"))
        .filter_map(|dir| dir.ancestors().nth(3));
    roots.find_map(|root| {
        let listed = Dir::read_from(trust.open_dir(root)?).ok()?;
        let mut themes: Vec<OsString> = listed
            .filter_map(Result::ok)
            .take(MAX_THEMES_LISTED)
            .map(|entry| OsString::from(OsStr::from_bytes(entry.file_name().to_bytes())))
            .filter(|theme| !theme.as_bytes().starts_with(b".") && theme != "hicolor")
            .collect();
        themes.sort();
        themes.truncate(MAX_THEMES);
        themes.iter().find_map(|theme| {
            THEME_APPS
                .iter()
                .find_map(|apps| icon_in(&root.join(theme).join(apps), name, trust, layers))
        })
    })
}

/// The icon file `bytes`, of the kind its `extension` says, made small:
/// an SVG of at most [`MAX_SVG_NODES`] elements drawn, or a picture whose
/// header names an image at most [`MAX_ICON_SIDE`] on a side decoded.
fn decode_icon(bytes: &[u8], extension: &str) -> Option<Arc<Pixmap>> {
    if extension.eq_ignore_ascii_case("svg") {
        return decode_svg_icon(bytes);
    }
    let max_pixels = u64::from(MAX_ICON_SIDE) * u64::from(MAX_ICON_SIDE);
    let picture =
        crate::ui::image_view::decode_within(bytes.to_vec(), None, MAX_ICON_SIDE, max_pixels)
            .ok()?;
    crate::ui::icons::shrink(picture.pixmap().clone()).map(Arc::new)
}

/// Decodes an icon file whose format isn't known from its name (such as an
/// `AppDir`'s `.DirIcon`), sniffing SVG versus raster bytes.
fn decode_icon_sniffed(bytes: &[u8]) -> Option<Arc<Pixmap>> {
    let trimmed = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map_or(bytes, |at| &bytes[at..]);
    if trimmed.starts_with(b"<") {
        decode_svg_icon(bytes)
    } else {
        decode_icon(bytes, "png")
    }
}

/// Whether `dir` is a shared system or user root directory rather than a
/// self-contained application bundle directory.
fn is_shared_dir(dir: &Path, home: &Path) -> bool {
    const SHARED_SYSTEM: &[&str] = &[
        "/",
        "/bin",
        "/sbin",
        "/usr",
        "/usr/bin",
        "/usr/sbin",
        "/usr/local",
        "/usr/local/bin",
        "/usr/local/sbin",
        "/usr/lib",
        "/usr/libexec",
        "/opt",
        "/tmp",
        "/var",
        "/etc",
        "/home",
    ];
    if SHARED_SYSTEM.iter().any(|shared| dir == Path::new(shared)) {
        return true;
    }
    if dir == home {
        return true;
    }
    [
        "Desktop",
        "Downloads",
        "Documents",
        "Trash",
        ".local",
        ".local/bin",
        ".local/share",
    ]
    .iter()
    .any(|rel| dir == home.join(rel))
}

/// Candidate bundle roots for an executable at `exe`: its parent directory
/// and, when that directory is named `bin`, its grandparent (for Unix
/// prefix tarballs whose binaries live in `<bundle>/bin/`).
fn bundle_roots_for_exe(exe: &Path, home: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let Some(dir) = exe.parent() else {
        return roots;
    };
    if !is_shared_dir(dir, home) {
        roots.push(dir.to_path_buf());
    }
    if dir.file_name() == Some(OsStr::new("bin"))
        && let Some(parent) = dir.parent()
        && !is_shared_dir(parent, home)
    {
        roots.push(parent.to_path_buf());
    }
    roots
}

/// Distinct plain icon stem candidates derived from `app_id` and
/// `exe_stem` (including the last reverse-DNS segment and a `-bin`
/// stripped stem).
fn candidate_icon_names(app_id: &str, exe_stem: Option<&str>) -> Vec<String> {
    let mut names = Vec::new();
    let mut push = |raw: &str| {
        let stripped = strip_icon_extension(raw.strip_suffix(".desktop").unwrap_or(raw)).trim();
        if stripped.is_empty() || stripped.starts_with('.') || stripped.contains('/') {
            return;
        }
        if !names.iter().any(|seen: &String| seen == stripped) {
            names.push(stripped.to_owned());
        }
        let lower = stripped.to_ascii_lowercase();
        if !names.iter().any(|seen| seen == &lower) {
            names.push(lower);
        }
    };
    if !app_id.is_empty() {
        push(app_id);
        let stripped = app_id.strip_suffix(".desktop").unwrap_or(app_id);
        if let Some((_, tail)) = stripped.rsplit_once('.') {
            push(tail);
        }
    }
    if let Some(stem) = exe_stem {
        push(stem);
        if let Some(base) = stem.strip_suffix("-bin") {
            push(base);
        }
    }
    push("icon");
    names
}

/// Picks the best square icon file in `dir` (such as a toolkit's
/// `chrome/icons/default/` directory), preferring the smallest side at
/// least [`crate::ui::icons::STORED_ICON`], else the largest, reading only
/// headers until the winning file is chosen.
fn best_icon_in_dir(dir: &Path, trust: &Trust) -> Option<Arc<Pixmap>> {
    let dir_fd = trust.open_dir(dir)?;
    let trusted = trust.trusts(dir);
    let listed = Dir::read_from(&dir_fd).ok()?;
    let stored = u32::try_from(crate::ui::icons::STORED_ICON).unwrap_or(128);
    let mut candidates: Vec<((bool, u32), String, String)> = Vec::new();
    for entry in listed.filter_map(Result::ok).take(MAX_BUNDLE_DIR_ENTRIES) {
        let raw = entry.file_name();
        let Some(name) = OsStr::from_bytes(raw.to_bytes()).to_str() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let Some(ext) = Path::new(name).extension().and_then(OsStr::to_str) else {
            continue;
        };
        if !is_icon_extension(ext) {
            continue;
        }
        let side = if ext.eq_ignore_ascii_case("svg") {
            stored
        } else if ext.eq_ignore_ascii_case("png") {
            let Some(side) = peek_png_side(&dir_fd, name, trusted, trust) else {
                continue;
            };
            side
        } else {
            // Non-PNG/SVG fallback: treat as medium size so PNG/SVG win when present.
            48
        };
        if side == 0 || side > MAX_ICON_SIDE {
            continue;
        }
        candidates.push((
            (side < stored, side.abs_diff(stored)),
            name.to_owned(),
            ext.to_owned(),
        ));
    }
    candidates.sort();
    candidates.into_iter().find_map(|(_, name, ext)| {
        let bytes = trust.read_at(&dir_fd, Path::new(&name), trusted, MAX_ICON_BYTES)?;
        decode_icon(&bytes, &ext)
    })
}

/// Reads only the first 24 bytes of a regular PNG file in `dir_fd` to get
/// its square side without loading the whole file.
fn peek_png_side(dir_fd: &OwnedFd, name: &str, trusted: bool, trust: &Trust) -> Option<u32> {
    let flags = if trusted {
        FILE_FLAGS
    } else {
        FILE_FLAGS | OFlags::NOFOLLOW
    };
    let fd = openat(dir_fd, name, flags, Mode::empty()).ok()?;
    if !trust.may(&fd, OTHER_READ) {
        return None;
    }
    let file = File::from(fd);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut header = [0_u8; 24];
    file.take(24).read_exact(&mut header).ok()?;
    let (w, h) = png_size(&header)?;
    (w == h && w > 0).then_some(w)
}

/// Searches standard Linux portable application bundle locations inside
/// `bundle_dir` for an app icon, without touching arbitrary user images.
fn bundle_icon_in_dir(
    bundle_dir: &Path,
    names: &[String],
    trust: &Trust,
    layers: Option<&Path>,
) -> Option<Arc<Pixmap>> {
    let dir_fd = trust.open_dir(bundle_dir)?;
    let trusted = trust.trusts(bundle_dir);

    // 1. Standard AppDir `.DirIcon` (regular file, or link only when trusted).
    if let Some(bytes) = trust.read_at(&dir_fd, Path::new(".DirIcon"), trusted, MAX_ICON_BYTES)
        && let Some(icon) = decode_icon_sniffed(&bytes)
    {
        return Some(icon);
    }

    // 2. Direct `<name>.<ext>` in the bundle root.
    for name in names {
        if let Some(icon) = icon_in(bundle_dir, name, trust, layers) {
            return Some(icon);
        }
    }

    // 3. A `.desktop` entry directly in the bundle root (AppDir convention).
    if let Ok(listed) = Dir::read_from(&dir_fd) {
        for entry in listed.filter_map(Result::ok).take(MAX_BUNDLE_DIR_ENTRIES) {
            let raw = entry.file_name();
            let Some(file) = OsStr::from_bytes(raw.to_bytes()).to_str() else {
                continue;
            };
            if !file.ends_with(".desktop") {
                continue;
            }
            let Some(bytes) = trust.read_at(&dir_fd, Path::new(file), trusted, MAX_ENTRY_LEN)
            else {
                continue;
            };
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };
            if let Some(icon_key) = desktop_icon_key(&text) {
                let stem = strip_icon_extension(&icon_key);
                if !stem.is_empty() && !stem.starts_with('.') && !stem.contains('/') {
                    if let Some(icon) = icon_in(bundle_dir, stem, trust, layers) {
                        return Some(icon);
                    }
                    if let Some(icon) =
                        bundle_hicolor_icon(bundle_dir, &[stem.to_owned()], trust, layers)
                    {
                        return Some(icon);
                    }
                }
            }
        }
    }

    // 4. Standard bundled Freedesktop icon hierarchies (`usr/share/icons/hicolor`,
    //    `share/icons/hicolor`, `icons/hicolor`).
    if let Some(icon) = bundle_hicolor_icon(bundle_dir, names, trust, layers) {
        return Some(icon);
    }

    // 5. Standard toolkit/bundle icon subdirectories (`icons`, XUL/Gecko
    //    `browser/chrome/icons/default` and `chrome/icons/default`, and
    //    Electron `resources/app` / `resources`).
    let icons_dir = bundle_dir.join("icons");
    for name in names
        .iter()
        .map(String::as_str)
        .chain(std::iter::once("app"))
    {
        if let Some(icon) = icon_in(&icons_dir, name, trust, layers) {
            return Some(icon);
        }
    }
    for default_dir in [
        bundle_dir.join("browser/chrome/icons/default"),
        bundle_dir.join("chrome/icons/default"),
    ] {
        if let Some(icon) = best_icon_in_dir(&default_dir, trust) {
            return Some(icon);
        }
    }
    for res_dir in [
        bundle_dir.join("resources/app"),
        bundle_dir.join("resources"),
        bundle_dir.join("resources/app/icons"),
    ] {
        for name in names
            .iter()
            .map(String::as_str)
            .chain(std::iter::once("app"))
        {
            if let Some(icon) = icon_in(&res_dir, name, trust, layers) {
                return Some(icon);
            }
        }
    }
    None
}

/// Looks up any of `names` inside bundled `hicolor` hierarchies under
/// `bundle_dir`.
fn bundle_hicolor_icon(
    bundle_dir: &Path,
    names: &[String],
    trust: &Trust,
    layers: Option<&Path>,
) -> Option<Arc<Pixmap>> {
    for rel in [
        "usr/share/icons/hicolor",
        "share/icons/hicolor",
        "icons/hicolor",
    ] {
        let base = bundle_dir.join(rel);
        for size in ICON_SIZES {
            let dir = base.join(size).join("apps");
            for name in names {
                if let Some(icon) = icon_in(&dir, name, trust, layers) {
                    return Some(icon);
                }
            }
        }
    }
    None
}

/// Extracts the unescaped `Icon=` value from the `[Desktop Entry]` group
/// of a `.desktop` file.
fn desktop_icon_key(text: &str) -> Option<String> {
    let mut in_entry = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            if in_entry {
                break;
            }
            in_entry = line == ENTRY_GROUP;
            continue;
        }
        if in_entry
            && let Some((key, value)) = line.split_once('=')
            && key.trim() == "Icon"
        {
            let value = unescape(value.trim());
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

/// Discovers an icon for a portable or uninstalled executable at `exe`
/// (such as a running Wayland client's `/proc/<pid>/exe`), reading only
/// standard bundle icon locations under `Trust` confinement.
#[must_use]
pub fn bundle_icon(
    exe: &Path,
    app_id: &str,
    home: &Path,
    owner_uid: Option<u32>,
) -> Option<Arc<Pixmap>> {
    bundle_icon_with_layers(exe, app_id, home, layers().as_deref(), owner_uid)
}

/// [`bundle_icon`] with an explicit overlay `layers` directory for tests.
fn bundle_icon_with_layers(
    exe: &Path,
    app_id: &str,
    home: &Path,
    layers: Option<&Path>,
    owner_uid: Option<u32>,
) -> Option<Arc<Pixmap>> {
    // Only look inside plain paths under the user's home or system package
    // directories (`/usr`, `/opt`), never `..` traversals or `/tmp`/`/var`.
    if !is_plain_absolute(exe) {
        return None;
    }
    let allowed = exe.starts_with(home) || exe.starts_with("/usr") || exe.starts_with("/opt");
    if !allowed {
        return None;
    }
    let exe_stem = exe.file_stem().and_then(OsStr::to_str);
    let names = candidate_icon_names(app_id, exe_stem);
    let trust = Trust::for_package_icons(Some(home), layers, owner_uid, false);
    for root in bundle_roots_for_exe(exe, home) {
        let candidates = if root.starts_with("/usr") || root.starts_with("/opt") {
            container_paths(&root, layers)
        } else {
            vec![root]
        };
        for dir in candidates {
            if let Some(icon) = bundle_icon_in_dir(&dir, &names, &trust, layers) {
                return Some(icon);
            }
        }
    }
    None
}

/// Whether `folder_name` (such as `"zen"` or `"blender-4.3.0-linux-x64"`)
/// identifies the bundle whose main executable is `exe_name`.
fn folder_matches_exe(folder_name: &str, exe_name: &str) -> bool {
    if exe_name.eq_ignore_ascii_case("AppRun") {
        return true;
    }
    if exe_name.len() < 2 {
        return false;
    }
    let folder = folder_name.to_ascii_lowercase();
    let exe = exe_name.to_ascii_lowercase();
    if folder == exe {
        return true;
    }
    folder
        .strip_prefix(&exe)
        .is_some_and(|rest| rest.starts_with('-') || rest.starts_with('_') || rest.starts_with('.'))
}

/// Resolves an icon for an executable file `exe_name` listed in `dir`
/// (in Files): either an exact sibling `<exe_name>.<ext>`, or the
/// containing bundle's icon when `exe_name` is the bundle's main
/// executable (matching `dir`'s name or `AppRun`), never applying a bundle
/// logo to helper binaries.
#[must_use]
pub fn executable_bundle_icon(
    dir: &Path,
    exe_name: &str,
    home: &Path,
    owner_uid: Option<u32>,
) -> Option<Arc<Pixmap>> {
    if !is_plain_absolute(dir) {
        return None;
    }
    let active_layers = layers();
    let allowed = dir.starts_with(home) || dir.starts_with("/usr") || dir.starts_with("/opt");
    if !allowed {
        return None;
    }
    let mut trust =
        Trust::for_package_icons(Some(home), active_layers.as_deref(), owner_uid, false);
    // When called in-process by Files (running as the unprivileged seat
    // user, `owner_uid == None`), Files already runs with the user's own
    // kernel DAC credentials, so allow reading user-owned `0600` icons in
    // `home` while still enforcing `O_NOFOLLOW`.
    if owner_uid.is_none() && dir.starts_with(home) {
        trust.require_other = false;
    }
    if !exe_name.is_empty()
        && !exe_name.starts_with('.')
        && !exe_name.contains('/')
        && let Some(icon) = icon_in(dir, exe_name, &trust, active_layers.as_deref())
    {
        return Some(icon);
    }
    if is_shared_dir(dir, home) {
        return None;
    }
    let folder_name = dir.file_name().and_then(OsStr::to_str)?;
    if !folder_matches_exe(folder_name, exe_name) {
        return None;
    }
    let names = candidate_icon_names("", Some(exe_name));
    bundle_icon_in_dir(dir, &names, &trust, active_layers.as_deref())
}

/// Draws a small SVG icon at [`crate::ui::icons::STORED_ICON`] on its
/// longer side, centered on a square: nothing it names is read from the
/// disk ([`crate::ui::image_view::parse_svg`]).
fn decode_svg_icon(bytes: &[u8]) -> Option<Arc<Pixmap>> {
    let tree = crate::ui::image_view::parse_svg(bytes).ok()?;
    if svg_nodes(tree.root(), 0) > MAX_SVG_NODES {
        return None;
    }
    let side = crate::ui::icons::STORED_ICON;
    let drawing = tree.size();
    let full = crate::shell::to_f32(side);
    let scale = full / drawing.width().max(drawing.height());
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let side = u32::try_from(side).ok()?;
    let mut pixmap = Pixmap::new(side, side)?;
    let offset = |length: f32| (full - length * scale) / 2.0;
    let transform = tiny_skia::Transform::from_scale(scale, scale)
        .post_translate(offset(drawing.width()), offset(drawing.height()));
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    Some(Arc::new(pixmap))
}

/// How many elements `group` holds at every depth, counted from `seen`
/// and no further than just past [`MAX_SVG_NODES`].
fn svg_nodes(group: &resvg::usvg::Group, mut seen: usize) -> usize {
    for node in group.children() {
        seen += 1;
        if let resvg::usvg::Node::Group(inner) = node {
            seen = svg_nodes(inner, seen);
        }
        if seen > MAX_SVG_NODES {
            break;
        }
    }
    seen
}

/// A PNG's width and height, from its `IHDR` chunk, which comes first,
/// right after the signature.
pub(crate) fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let rest = bytes.strip_prefix(PNG_SIGNATURE)?;
    let header = rest.get(4..16)?;
    if header.get(..4)? != PNG_HEADER {
        return None;
    }
    let side = |at: usize| Some(u32::from_be_bytes(header.get(at..at + 4)?.try_into().ok()?));
    Some((side(4)?, side(8)?))
}

/// The entry made up for `browser` when no desktop entry names it.
/// Its icon is the one named after the program.
fn browser_entry(browser: &OsStr, icon_dirs: &[PathBuf], trust: &Trust) -> AppEntry {
    let name = file_name(browser);
    let chromium = name.is_some_and(|name| CHROMIUM_NAMES.contains(&name));
    AppEntry {
        id: BROWSER_ID.to_owned(),
        name: if chromium { "Chromium" } else { "Web Browser" }.to_owned(),
        comment: Some("Browse the web".to_owned()),
        program: browser.to_owned(),
        args: Vec::new(),
        is_browser: true,
        icon: name.and_then(|name| find_icon(name, icon_dirs, false, trust)),
        icon_name: name.map(str::to_owned),
        ..AppEntry::default()
    }
}

/// The file name of `program`, as text.
fn file_name(program: &OsStr) -> Option<&str> {
    Path::new(program).file_name()?.to_str()
}

/// Whether `program` is the Seat's `browser`: the same program by file
/// name, or another of Chromium's family when the browser is one.
pub(crate) fn is_browser(program: &OsStr, browser: &OsStr) -> bool {
    let (Some(program), Some(browser)) = (file_name(program), file_name(browser)) else {
        return false;
    };
    let chromium = |name: &str| CHROMIUM_FAMILY.contains(&name);
    program == browser || (chromium(browser) && chromium(program))
}

/// The app the shortcut file `name` in `dir` starts: a regular file
/// `owner_uid` owns, when given, read without following a link, taking a
/// terminal or waiting on a FIFO, and parsed as an untrusted entry
/// ([`parse_untrusted_entry`]) named after the file without `.desktop`.
/// Also returns the `fstat` of the file read, so a stamp matches the
/// bytes parsed. The desktop, Files and opening a shortcut all read it so.
pub(crate) fn read_shortcut(
    dir: impl AsFd,
    name: &Path,
    icon_dirs: &[PathBuf],
    browser: &OsStr,
    owner_uid: Option<u32>,
) -> (Option<AppEntry>, Option<Stat>) {
    let Some(id) = name
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|file| file.strip_suffix(".desktop"))
        .filter(|id| !id.is_empty())
    else {
        return (None, None);
    };
    let Ok(fd) = openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | FILE_FLAGS,
        Mode::empty(),
    ) else {
        return (None, None);
    };
    let Ok(stat) = fstat(&fd) else {
        return (None, None);
    };
    if owner_uid.is_some_and(|owner| stat.st_uid != owner) {
        return (None, Some(stat));
    }
    let app = read_entry_file(File::from(fd))
        .and_then(|text| parse_untrusted_entry(id, &text, icon_dirs, browser, owner_uid));
    (app, Some(stat))
}

/// The app the desktop entry `text`, named `id`, describes, for an
/// untrusted user-owned desktop shortcut read by the root compositor:
/// ignores `TryExec` (avoiding root-privileged path probes) and looks its
/// `Icon` up by name or under [`PACKAGE_ICON_ROOTS`], never through an
/// untrusted link and only where `owner_uid` or world permissions allow
/// reading it ([`Trust`]). A `NoDisplay` entry is no shortcut.
pub(crate) fn parse_untrusted_entry(
    id: &str,
    text: &str,
    icon_dirs: &[PathBuf],
    browser: &OsStr,
    owner_uid: Option<u32>,
) -> Option<AppEntry> {
    let trust = Trust::nothing(owner_uid);
    parse_entry_inner(id, text, icon_dirs, browser, false, &trust).filter(|app| !app.no_display)
}

/// The app the desktop entry `text`, named `id`, describes. A `trusted`
/// entry's `TryExec` is probed and its `Icon` may be any absolute path; an
/// untrusted one's icon is looked up by name or under [`PACKAGE_ICON_ROOTS`].
/// Icons are read as `trust` says.
fn parse_entry_inner(
    id: &str,
    text: &str,
    icon_dirs: &[PathBuf],
    browser: &OsStr,
    trusted: bool,
    trust: &Trust,
) -> Option<AppEntry> {
    let mut in_entry = false;
    let mut keys: Vec<(&str, &str)> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            // Keys after the entry's group belong to actions and others.
            if in_entry {
                break;
            }
            in_entry = line == ENTRY_GROUP;
            continue;
        }
        if in_entry && let Some((key, value)) = line.split_once('=') {
            keys.push((key.trim(), value.trim()));
        }
    }
    let get = |name: &str| {
        keys.iter()
            .find(|(key, _)| *key == name)
            .map(|&(_, value)| value)
    };
    let flag = |name: &str| get(name) == Some("true");
    if get("Type") != Some("Application") || flag("Hidden") {
        return None;
    }
    // No terminal to run it in.
    if flag("Terminal") {
        return None;
    }
    if trusted
        && let Some(try_exec) = get("TryExec")
        && !program_exists(&unescape(try_exec))
    {
        return None;
    }
    let name = unescape(get("Name")?);
    if name.is_empty() {
        return None;
    }
    let exec = unescape(get("Exec")?);
    let mut command = split_exec(&exec, &name)?.into_iter();
    let program = OsString::from(command.next()?);
    let comment = get("Comment").map(unescape).filter(|text| !text.is_empty());
    let icon_name = get("Icon").map(unescape).filter(|icon| !icon.is_empty());
    let icon = icon_name
        .as_deref()
        .and_then(|icon| find_icon(icon, icon_dirs, trusted, trust))
        .or_else(|| {
            // Fallback for packaged apps installed under `/opt` or `/usr`
            // whose icon sits inside their application directory rather than
            // `hicolor` or `pixmaps`. Skipped when icons aren't requested
            // (`icon_dirs` empty) or for programs outside `/usr` and `/opt`.
            if icon_dirs.is_empty() {
                return None;
            }
            let exe = Path::new(&program);
            if !is_package_icon_path(exe) {
                return None;
            }
            let active_layers = layers();
            let stem = icon_name.as_deref().unwrap_or(id);
            bundle_icon_with_layers(
                exe,
                stem,
                Path::new("/"),
                active_layers.as_deref(),
                trust.owner_uid,
            )
        });
    Some(AppEntry {
        id: id.to_owned(),
        entry: None,
        is_browser: is_browser(&program, browser),
        name,
        comment,
        program,
        args: command.map(OsString::from).collect(),
        icon,
        icon_name,
        mime_types: get("MimeType")
            .map(|types| mime::parse_mime_types(&unescape(types)))
            .unwrap_or_default(),
        exec_template: Some(exec),
        no_display: flag("NoDisplay"),
        startup_wm_class: get("StartupWMClass")
            .map(unescape)
            .filter(|class| !class.is_empty()),
    })
}

/// The app among `apps` whose windows have the app id or `WM_CLASS`
/// `app_id`, ignoring case: by its desktop file id, else its entry's
/// `StartupWMClass`, else its program's file name, else its display name,
/// each tried over all the apps before the next.
#[must_use]
pub fn app_for_window<'a>(apps: &'a [AppEntry], app_id: &str) -> Option<&'a AppEntry> {
    let app_id = app_id.strip_suffix(".desktop").unwrap_or(app_id);
    if app_id.is_empty() {
        return None;
    }
    let named = |name: Option<&str>| name.is_some_and(|name| name.eq_ignore_ascii_case(app_id));
    apps.iter()
        .find(|app| named(Some(&app.id)))
        .or_else(|| {
            apps.iter()
                .find(|app| named(app.startup_wm_class.as_deref()))
        })
        .or_else(|| apps.iter().find(|app| named(file_name(&app.program))))
        .or_else(|| apps.iter().find(|app| named(Some(&app.name))))
}

/// Whether `program` runs: an executable file at its absolute path, or one
/// by its bare name in the apps' `PATH`. A relative path, such as
/// `../etc/x`, is no program.
fn program_exists(program: &str) -> bool {
    let path = Path::new(program);
    let executable = |path: &Path| {
        std::fs::metadata(path).is_ok_and(|metadata| {
            metadata.is_file() && metadata.permissions().mode() & EXECUTABLE != 0
        })
    };
    if path.is_absolute() {
        return executable(path);
    }
    if program.is_empty() || program.contains('/') {
        return false;
    }
    std::env::split_paths(APP_PATH).any(|dir| executable(&dir.join(path)))
}

/// A `string` value with its escapes undone: `\s`, `\n`, `\t`, `\r` and
/// `\\`. Any other backslash stays.
fn unescape(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            text.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => text.push(' '),
            Some('n') => text.push('\n'),
            Some('t') => text.push('\t'),
            Some('r') => text.push('\r'),
            // A backslash at the end stays, as one.
            Some('\\') | None => text.push('\\'),
            Some(other) => {
                text.push('\\');
                text.push(other);
            }
        }
    }
    text
}

/// An unescaped `Exec` value as its program and arguments: split at spaces
/// outside double quotes; in quotes, a backslash escapes `"`, `` ` ``, `$`
/// and `\`. `%c` is the app's `name`; the other field codes go, as no
/// file or address is passed: an argument that was only field codes goes
/// with them, and `%%` is a `%`. `None` for an unterminated quote or no
/// program.
fn split_exec(exec: &str, name: &str) -> Option<Vec<String>> {
    let (args, _) = expand_exec(exec, name, None)?;
    args.into_iter()
        .map(OsString::into_string)
        .collect::<Result<Vec<_>, _>>()
        .ok()
}

/// An unescaped `Exec` value as [`split_exec`] splits it, with `%f` and
/// `%F` as `file` and `%u` and `%U` as its `file:` URI, the first of them
/// only, and whether it had any of them. Nothing is ever interpreted as
/// a shell would: `$HOME` and spaces in the path stay as they are.
fn expand_exec(exec: &str, name: &str, file: Option<&Path>) -> Option<(Vec<OsString>, bool)> {
    let mut args = Vec::new();
    let mut arg = OsString::new();
    let push = |arg: &mut OsString, c: char| arg.push(c.encode_utf8(&mut [0; 4]));
    // Whether `arg` started, even if empty, as `""` does.
    let mut started = false;
    // Whether a field code was dropped from `arg`.
    let mut dropped = false;
    // Whether a file's field code came, and whether the file was put in.
    let (mut takes_file, mut put) = (false, false);
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => {
                if started && !(dropped && arg.is_empty()) {
                    args.push(std::mem::take(&mut arg));
                }
                arg.clear();
                started = false;
                dropped = false;
            }
            '"' => {
                started = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            escaped @ ('"' | '`' | '$' | '\\') => push(&mut arg, escaped),
                            other => {
                                push(&mut arg, '\\');
                                push(&mut arg, other);
                            }
                        },
                        other => push(&mut arg, other),
                    }
                }
            }
            '%' => {
                started = true;
                match chars.next() {
                    Some('%') => push(&mut arg, '%'),
                    Some('c') => arg.push(name),
                    Some(code @ ('f' | 'F' | 'u' | 'U')) => {
                        takes_file = true;
                        match file {
                            Some(file) if !put => {
                                put = true;
                                if matches!(code, 'f' | 'F') {
                                    arg.push(file.as_os_str());
                                } else {
                                    arg.push(crate::file_uri::encode(file));
                                }
                            }
                            _ => dropped = true,
                        }
                    }
                    // Another field code, or a lone `%` at the end: dropped.
                    _ => dropped = true,
                }
            }
            other => {
                started = true;
                push(&mut arg, other);
            }
        }
    }
    if started && !(dropped && arg.is_empty()) {
        args.push(arg);
    }
    (!args.first()?.is_empty()).then_some((args, takes_file))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// A fresh directory of desktop entries, deleted when dropped.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("hotseat-apps-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("mkdir");
            Self(path)
        }

        fn entry(&self, id: &str, text: &str) -> &Self {
            fs::write(self.0.join(format!("{id}.desktop")), text).expect("writes");
            self
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn app(name: &str, exec: &str) -> String {
        format!("[Desktop Entry]\nType=Application\nName={name}\nExec={exec}\n")
    }

    fn args(app: &AppEntry) -> Vec<&str> {
        app.args
            .iter()
            .map(|arg| arg.to_str().expect("utf-8"))
            .collect()
    }

    const CHROMIUM: &str = "chromium";

    #[test]
    fn reads_valid_entries_sorted_with_the_browser_first() {
        let dir = Dir::new("valid");
        dir.entry(
            "org.gnome.TextEditor",
            "# A comment\n[Desktop Entry]\nName=Text Editor\nName[de]=Texteditor\n\
             Comment=Edit text files\nType = Application\nExec=gnome-text-editor %U\n\
             [Desktop Action new-window]\nName=New Window\nExec=gnome-text-editor --new\n",
        )
        .entry(
            "chromium",
            "[Desktop Entry]\nType=Application\nName=Chromium\nExec=/usr/bin/chromium %U\n",
        )
        .entry("calc", &app("calculator", "galculator"))
        .entry("notes", "not a desktop entry at all");
        fs::write(dir.0.join("readme.txt"), app("Readme", "cat")).expect("writes");

        let apps = discover_apps(
            std::slice::from_ref(&dir.0),
            &[],
            OsStr::new(CHROMIUM),
            &Trust::default(),
        );
        let names: Vec<&str> = apps.iter().map(|app| app.name.as_str()).collect();
        assert_eq!(names, ["Chromium", "calculator", "Text Editor"]);
        let browser = &apps[0];
        assert!(browser.is_browser);
        assert_eq!(browser.program, "/usr/bin/chromium");
        assert_eq!(browser.args, Vec::<OsString>::new());
        let editor = &apps[2];
        assert_eq!(
            editor,
            &AppEntry {
                id: "org.gnome.TextEditor".to_owned(),
                entry: Some(dir.0.join("org.gnome.TextEditor.desktop")),
                name: "Text Editor".to_owned(),
                comment: Some("Edit text files".to_owned()),
                program: "gnome-text-editor".into(),
                args: Vec::new(),
                is_browser: false,
                icon: None,
                icon_name: None,
                exec_template: Some("gnome-text-editor %U".to_owned()),
                ..AppEntry::default()
            }
        );
    }

    #[test]
    fn exec_is_unquoted_as_the_specification_says() {
        let split = |exec: &str| split_exec(&unescape(exec), "App");
        assert_eq!(
            split(r#""/opt/My App/run" --title "a \"b\" c" plain"#),
            Some(vec![
                "/opt/My App/run".to_owned(),
                "--title".to_owned(),
                r#"a "b" c"#.to_owned(),
                "plain".to_owned()
            ])
        );
        // In the file, `\\` is one backslash before the Exec rules apply.
        assert_eq!(
            split(r#"app "\\$HOME" "\\`x\\`" "back\\\\slash""#),
            Some(vec![
                "app".to_owned(),
                "$HOME".to_owned(),
                "`x`".to_owned(),
                r"back\slash".to_owned()
            ])
        );
        // `\s` is a space before the Exec rules apply, so it splits too.
        assert_eq!(
            split(r"app\s--x"),
            Some(vec!["app".to_owned(), "--x".to_owned()])
        );
        assert_eq!(
            split(r#"app "" --empty-before"#),
            Some(vec![
                "app".to_owned(),
                String::new(),
                "--empty-before".to_owned()
            ])
        );
        assert_eq!(split(r#"app "unterminated"#), None);
        assert_eq!(split("   "), None);
        assert_eq!(split("%U"), None);
    }

    #[test]
    fn field_codes_go_and_double_percent_stays() {
        let split = |exec: &str| split_exec(exec, "My App").expect("valid");
        assert_eq!(split("app %u"), ["app"]);
        assert_eq!(split("app %U --flag %F"), ["app", "--flag"]);
        assert_eq!(split("app %f %i %k %d %D %n %N %v %m --x"), ["app", "--x"]);
        // `%c` is the app's name, one argument even with a space in it.
        assert_eq!(split("app --title %c"), ["app", "--title", "My App"]);
        assert_eq!(split("app --title=%c"), ["app", "--title=My App"]);
        assert_eq!(split("app --file=%f 100%%"), ["app", "--file=", "100%"]);
        assert_eq!(split("app %%u"), ["app", "%u"]);
    }

    #[test]
    fn hidden_and_broken_entries_are_skipped() {
        let dir = Dir::new("skipped");
        dir.entry(
            "nodisplay",
            &format!("{}NoDisplay=true\n", app("NoDisplay", "a")),
        )
        .entry("hidden", &format!("{}Hidden=true\n", app("Hidden", "b")))
        .entry(
            "terminal",
            &format!("{}Terminal=true\n", app("Terminal", "c")),
        )
        .entry(
            "tryexec",
            &format!("{}TryExec=/no/such/program\n", app("TryExec", "d")),
        )
        .entry(
            "link",
            "[Desktop Entry]\nType=Link\nName=Link\nURL=https://example.test\n",
        )
        .entry("noexec", "[Desktop Entry]\nType=Application\nName=NoExec\n")
        .entry("noname", "[Desktop Entry]\nType=Application\nExec=e\n")
        .entry("emptyname", &app("", "f"))
        .entry("badquote", &app("BadQuote", "\"g"))
        .entry("fieldonly", &app("FieldOnly", "%U"))
        .entry(
            "othergroup",
            "[Other]\nType=Application\nName=Other\nExec=h\n",
        )
        .entry(
            "visible",
            &format!("{}NoDisplay=false\n", app("Visible", "i")),
        );
        fs::write(dir.0.join("binary.desktop"), [0xff, 0xfe, 0x00]).expect("writes");
        fs::write(
            dir.0.join("huge.desktop"),
            format!(
                "{}Comment={}\n",
                app("Huge", "j"),
                "x".repeat(usize::try_from(MAX_ENTRY_LEN).expect("fits"))
            ),
        )
        .expect("writes");

        let apps = discover_apps(
            std::slice::from_ref(&dir.0),
            &[],
            OsStr::new(""),
            &Trust::default(),
        );
        let names: Vec<(&str, bool)> = apps
            .iter()
            .map(|app| (app.name.as_str(), app.no_display))
            .collect();
        // A `NoDisplay` app is kept, out of the Start menu, to open files.
        assert_eq!(names, [("NoDisplay", true), ("Visible", false)]);
    }

    #[test]
    fn an_earlier_directory_hides_a_later_ones_entry() {
        let user = Dir::new("user");
        let system = Dir::new("system");
        user.entry("editor", &app("My Editor", "editor --mine"))
            .entry("game", &format!("{}Hidden=true\n", app("Game", "game")));
        system
            .entry("editor", &app("Editor", "editor"))
            .entry("game", &app("Game", "game"))
            .entry("files", &app("Files", "nautilus --new-window"));

        let apps = discover_apps(
            &[user.0.clone(), system.0.clone()],
            &[],
            OsStr::new(CHROMIUM),
            &Trust::default(),
        );
        let found: Vec<(&str, Vec<&str>)> = apps
            .iter()
            .map(|app| (app.name.as_str(), args(app)))
            .collect();
        assert_eq!(
            found,
            [
                ("Chromium", vec![]),
                ("Files", vec!["--new-window"]),
                ("My Editor", vec!["--mine"]),
            ]
        );
    }

    #[test]
    fn the_browser_is_always_offered() {
        let missing = PathBuf::from("/no/such/applications");
        for dirs in [&[][..], &[missing][..]] {
            let apps = discover_apps(
                dirs,
                &[],
                OsStr::new("/usr/bin/chromium"),
                &Trust::default(),
            );
            assert_eq!(
                apps,
                [AppEntry {
                    id: BROWSER_ID.to_owned(),
                    name: "Chromium".to_owned(),
                    comment: Some("Browse the web".to_owned()),
                    program: "/usr/bin/chromium".into(),
                    args: Vec::new(),
                    is_browser: true,
                    icon: None,
                    icon_name: Some("chromium".to_owned()),
                    ..AppEntry::default()
                }]
            );
        }
        assert_eq!(
            discover_apps(&[], &[], OsStr::new("firefox"), &Trust::default())[0].name,
            "Web Browser"
        );
        assert_eq!(
            discover_apps(&[], &[], OsStr::new(""), &Trust::default()),
            []
        );
    }

    #[test]
    fn the_browser_is_known_by_its_file_name_or_family() {
        let browser = OsStr::new("chromium");
        for program in [
            "chromium",
            "/usr/bin/chromium",
            "chromium-browser",
            "google-chrome-stable",
        ] {
            assert!(is_browser(OsStr::new(program), browser), "{program}");
        }
        for program in [
            "firefox",
            "/usr/bin/chromiumish/editor",
            "chromium-bsu",
            "/usr/games/chromium-bsu",
            "google-chrome-sandbox",
            "",
        ] {
            assert!(!is_browser(OsStr::new(program), browser), "{program}");
        }
        assert!(is_browser(
            OsStr::new("/usr/bin/firefox"),
            OsStr::new("firefox")
        ));
        assert!(!is_browser(OsStr::new("chromium"), OsStr::new("firefox")));
    }

    #[test]
    fn a_fifo_in_place_of_an_entry_is_skipped_without_waiting() {
        let dir = Dir::new("fifo");
        dir.entry("calc", &app("Calculator", "galculator"));
        let fifo = dir.0.join("hang.desktop");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo runs");
        assert!(made.success());
        let dirs = vec![dir.0.clone()];
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(discover_apps(&dirs, &[], OsStr::new(""), &Trust::default()));
        });
        let apps = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("a FIFO never holds up reading the apps");
        let names: Vec<&str> = apps.iter().map(|app| app.name.as_str()).collect();
        assert_eq!(names, ["Calculator"]);
    }

    #[test]
    fn try_exec_names_an_executable_file_by_path_or_bare_name() {
        let dir = Dir::new("tryexec");
        let program = dir.0.join("tool");
        fs::write(&program, "#!/bin/sh\n").expect("writes");
        fs::set_permissions(&program, fs::Permissions::from_mode(0o644)).expect("chmod");
        let program = program.display().to_string();
        assert!(!program_exists(&program), "not executable");
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).expect("chmod");
        assert!(program_exists(&program));
        assert!(program_exists("sh"), "a bare name in the apps' PATH");
        for refused in ["../../bin/sh", "bin/sh", "./sh", "", "/no/such/program"] {
            assert!(!program_exists(refused), "{refused}");
        }
        assert!(!program_exists(&dir.0.display().to_string()), "a directory");
    }

    #[test]
    fn the_menu_reads_a_bounded_number_of_entries() {
        let dir = Dir::new("flood");
        for index in 0..(MAX_APPS + 10) {
            dir.entry(
                &format!("app{index:04}"),
                &app(&format!("App {index:04}"), "a"),
            );
        }
        let apps = discover_apps(
            std::slice::from_ref(&dir.0),
            &[],
            OsStr::new(""),
            &Trust::default(),
        );
        assert_eq!(apps.len(), MAX_APPS);
    }

    #[test]
    fn nested_desktop_entries_are_discovered_and_overridden_by_desktop_id() {
        let user = Dir::new("nested-user");
        let system = Dir::new("nested-sys");
        fs::create_dir_all(system.0.join("vendor")).expect("mkdir");
        fs::write(
            system.0.join("vendor/editor.desktop"),
            app("System Editor", "editor"),
        )
        .expect("writes");
        fs::write(
            system.0.join("vendor/hidden.desktop"),
            app("Hidden Tool", "tool"),
        )
        .expect("writes");
        fs::write(
            system.0.join("vendor/notes.desktop"),
            app("Vendor Notes", "notes"),
        )
        .expect("writes");
        // Earlier directory overrides `vendor/editor.desktop` via its FreeDesktop
        // dashed id, and masks `vendor/hidden.desktop` via subdirectory override.
        fs::write(
            user.0.join("vendor-editor.desktop"),
            app("Custom Editor", "custom-editor"),
        )
        .expect("writes");
        fs::create_dir_all(user.0.join("vendor")).expect("mkdir");
        fs::write(
            user.0.join("vendor/hidden.desktop"),
            "[Desktop Entry]\nType=Application\nNoDisplay=true\n",
        )
        .expect("writes");
        // A directory symlink cycle is ignored safely.
        std::os::unix::fs::symlink(&system.0, system.0.join("vendor/loop")).expect("symlink");

        let apps = discover_apps(
            &[user.0.clone(), system.0.clone()],
            &[],
            OsStr::new(""),
            &Trust::default(),
        );
        let found: Vec<(&str, &str)> = apps
            .iter()
            .map(|entry| (entry.id.as_str(), entry.name.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("vendor-editor", "Custom Editor"),
                ("vendor-notes", "Vendor Notes"),
            ]
        );
    }

    /// A PNG of `width` by `height`, one color.
    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut image = Pixmap::new(width, height).expect("pixmap");
        image.fill(tiny_skia::Color::from_rgba8(0x1A, 0x73, 0xE8, 0xFF));
        image.encode_png().expect("encodes")
    }

    fn with_icon(name: &str, icon: &str) -> String {
        format!("{}Icon={icon}\n", app(name, "a"))
    }

    #[test]
    fn an_entrys_icon_is_found_by_name_in_order_or_by_absolute_path() {
        let dir = Dir::new("icons");
        let (big, small, pixmaps) = (
            dir.0.join("hicolor/64x64/apps"),
            dir.0.join("hicolor/48x48/apps"),
            dir.0.join("pixmaps"),
        );
        for icons in [&big, &small, &pixmaps] {
            fs::create_dir_all(icons).expect("mkdir");
        }
        fs::write(small.join("chromium.png"), png(48, 48)).expect("writes");
        fs::write(pixmaps.join("chromium.png"), png(32, 32)).expect("writes");
        fs::write(pixmaps.join("gimp.png"), png(512, 256)).expect("writes");
        fs::write(dir.0.join("own.png"), png(16, 16)).expect("writes");
        let own = dir.0.join("own.png").display().to_string();
        let apps_dir = dir.0.join("applications");
        fs::create_dir_all(&apps_dir).expect("mkdir");
        for (id, icon) in [
            ("chromium", "chromium"),
            ("gimp", "gimp.png"),
            ("own", own.as_str()),
            ("missing", "no-such-icon"),
        ] {
            fs::write(apps_dir.join(format!("{id}.desktop")), with_icon(id, icon)).expect("writes");
        }

        let icon_dirs = [big, small, pixmaps];
        let apps = discover_apps(&[apps_dir], &icon_dirs, OsStr::new(""), &Trust::default());
        let sizes: Vec<(&str, Option<(u32, u32)>)> = apps
            .iter()
            .map(|app| {
                let size = app.icon.as_ref().map(|icon| (icon.width(), icon.height()));
                (app.id.as_str(), size)
            })
            .collect();
        assert_eq!(
            sizes,
            [
                // The first directory holding it wins: `48x48` before
                // `pixmaps`.
                ("chromium", Some((48, 48))),
                // A large icon is kept small, its shape kept.
                ("gimp", Some((128, 64))),
                ("missing", None),
                ("own", Some((16, 16))),
            ]
        );
        // The browser's made-up entry takes the icon named after it.
        let browser = discover_apps(
            &[],
            &icon_dirs,
            OsStr::new("/usr/bin/chromium"),
            &Trust::default(),
        );
        assert!(browser[0].icon.is_some());
    }

    /// A `width` by `height` picture in `format`, encoded.
    fn picture(width: u32, height: u32, format: image::ImageFormat) -> Vec<u8> {
        let rgba = image::RgbaImage::from_pixel(width, height, image::Rgba([26, 115, 232, 255]));
        let mut image = image::DynamicImage::ImageRgba8(rgba);
        if format == image::ImageFormat::Jpeg {
            image = image::DynamicImage::ImageRgb8(image.to_rgb8());
        }
        let mut bytes = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bytes, format).expect("encodes");
        bytes.into_inner()
    }

    #[test]
    fn webp_jpeg_and_ico_icons_are_found_and_a_huge_one_refused_by_its_header() {
        use image::ImageFormat::{Ico, Jpeg, WebP};
        let dir = Dir::new("formats");
        let write =
            |name: &str, bytes: Vec<u8>| fs::write(dir.0.join(name), bytes).expect("writes");
        write("web.webp", picture(64, 32, WebP));
        write("photo.jpg", picture(48, 48, Jpeg));
        write("photo2.jpeg", picture(40, 40, Jpeg));
        write("old.ico", picture(32, 32, Ico));
        write("huge.webp", picture(MAX_ICON_SIDE + 1, 8, WebP));
        // A PNG before any other kind, in each directory.
        write("both.webp", picture(16, 16, WebP));
        write("both.png", png(24, 24));
        let icon_dirs = [dir.0.clone()];
        let found = |name: &str| {
            find_icon(name, &icon_dirs, true, &Trust::default())
                .map(|icon| (icon.width(), icon.height()))
        };
        assert_eq!(found("web"), Some((64, 32)));
        assert_eq!(found("web.webp"), Some((64, 32)));
        assert_eq!(found("photo"), Some((48, 48)));
        assert_eq!(found("photo2.jpeg"), Some((40, 40)));
        assert_eq!(found("old"), Some((32, 32)));
        assert_eq!(found("huge"), None);
        assert_eq!(found("both"), Some((24, 24)));
        let absolute = dir.0.join("old.ico").display().to_string();
        assert_eq!(found(&absolute), Some((32, 32)));
    }

    #[test]
    fn an_icon_no_hicolor_folder_has_is_found_in_another_installed_theme() {
        let share = Dir::new("themes");
        let icon_dirs = icon_dirs(&share.0.join("home"), vec![share.0.clone()]);
        let icons = share.0.join("icons");
        for (theme, apps) in [
            ("Pale", "apps/48"),
            ("Bold", "64x64/apps"),
            (".cache", "48x48/apps"),
        ] {
            fs::create_dir_all(icons.join(theme).join(apps)).expect("mkdir");
        }
        fs::create_dir_all(icons.join("hicolor/scalable/apps")).expect("mkdir");
        fs::write(icons.join("Pale/apps/48/themed.png"), png(48, 48)).expect("writes");
        fs::write(icons.join("Bold/64x64/apps/themed.png"), png(64, 64)).expect("writes");
        fs::write(icons.join(".cache/48x48/apps/hidden.png"), png(48, 48)).expect("writes");
        let found = |name: &str| {
            find_icon(name, &icon_dirs, false, &Trust::default())
                .map(|icon| (icon.width(), icon.height()))
        };
        // Themes by name: `Bold` before `Pale`.
        assert_eq!(found("themed"), Some((64, 64)));
        assert_eq!(found("hidden"), None, "no hidden folder is a theme");
        fs::write(icons.join("hicolor/scalable/apps/themed.png"), png(16, 16)).expect("writes");
        assert_eq!(found("themed"), Some((16, 16)), "hicolor first");
    }

    #[test]
    fn the_persons_own_apps_and_the_containers_packages_may_go_but_the_images_stay() {
        let dir = Dir::new("removal");
        let (home, layers, image) = (
            dir.0.join("home"),
            dir.0.join("layers"),
            dir.0.join("image"),
        );
        let upper = layers.join("usr/upper/share/applications");
        let image_apps = image.join("usr/share/applications");
        for folder in [&upper, &image_apps] {
            fs::create_dir_all(folder).expect("mkdir");
        }
        fs::write(image_apps.join("changed.desktop"), "").expect("writes");
        let removal = |entry: &Path| removal(entry, &home, Some(&layers), &image);
        let own = home.join(".local/share/applications/notes.desktop");
        assert_eq!(removal(&own), Some(Removal::Entry(own.clone())));
        assert_eq!(
            removal(&upper.join("tool.desktop")),
            Some(Removal::Package(PathBuf::from(
                "/usr/share/applications/tool.desktop"
            )))
        );
        assert_eq!(
            removal(&layers.join("usr/upper/local/share/applications/kit/tool.desktop")),
            Some(Removal::Package(PathBuf::from(
                "/usr/local/share/applications/kit/tool.desktop"
            )))
        );
        // The layer only changed the image's own entry.
        assert_eq!(removal(&upper.join("changed.desktop")), None);
        assert_eq!(removal(&image_apps.join("changed.desktop")), None);
        assert_eq!(removal(&home.join("Desktop/notes.desktop")), None);
        let none = super::removal(&upper.join("tool.desktop"), &home, None, &image);
        assert_eq!(none, None, "no layers, no packages of the container's");
    }

    #[test]
    fn a_shortcut_may_name_only_the_images_own_icons_by_path() {
        let trust = Trust::nothing(Some(1000));
        for (path, image) in [
            ("/usr/share/icons/hicolor/48x48/apps/app.png", true),
            ("/usr/share/pixmaps/app.png", true),
            ("/home/seat/app.png", false),
            (
                "/var/lib/hotseat-data/layers/usr/upper/share/icons/app.png",
                false,
            ),
            ("/usr/share/iconsx/app.png", false),
        ] {
            assert_eq!(trust.is_image_icon(Path::new(path)), image, "{path}");
        }
    }

    #[test]
    fn an_svg_icon_stands_in_for_a_missing_png_and_a_heavy_one_is_refused() {
        let dir = Dir::new("svg-icons");
        let (sized, scalable) = (
            dir.0.join("hicolor/48x48/apps"),
            dir.0.join("hicolor/scalable/apps"),
        );
        for icons in [&sized, &scalable] {
            fs::create_dir_all(icons).expect("mkdir");
        }
        let svg = |inner: &str| {
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="12">{inner}</svg>"#
            )
        };
        let rect = r#"<rect width="24" height="12" fill="red"/>"#;
        fs::write(scalable.join("drawn.svg"), svg(rect)).expect("writes");
        // A PNG in any directory comes before an SVG.
        fs::write(scalable.join("both.svg"), svg(rect)).expect("writes");
        fs::write(sized.join("both.png"), png(48, 48)).expect("writes");
        let many = rect.repeat(MAX_SVG_NODES + 1);
        fs::write(scalable.join("heavy.svg"), svg(&many)).expect("writes");
        let nested = |depth: usize| {
            svg(&format!(
                "{}{rect}{}",
                "<g>".repeat(depth),
                "</g>".repeat(depth)
            ))
        };
        fs::write(scalable.join("nested.svg"), nested(120)).expect("writes");
        fs::write(scalable.join("deep.svg"), nested(MAX_SVG_NODES)).expect("writes");

        let icon_dirs = [sized, scalable];
        let found = |name: &str| {
            find_icon(name, &icon_dirs, true, &Trust::default())
                .map(|icon| (icon.width(), icon.height()))
        };
        let stored = u32::try_from(crate::ui::icons::STORED_ICON).expect("fits");
        let square = Some((stored, stored));
        assert_eq!(found("drawn"), square, "centered on a square");
        assert_eq!(found("drawn.svg"), square);
        assert_eq!(found("both"), Some((48, 48)));
        assert_eq!(found("heavy"), None);
        // Drawn deep in groups, it fits a test thread's stack; deeper, it
        // is refused before it could overflow it.
        assert_eq!(found("nested"), square);
        assert_eq!(found("deep"), None);
    }

    #[test]
    fn icon_names_never_leave_the_icon_directories() {
        let dir = Dir::new("icon-escape");
        let icons = dir.0.join("icons");
        fs::create_dir_all(&icons).expect("mkdir");
        fs::write(dir.0.join("secret.png"), png(8, 8)).expect("writes");
        let secret = dir.0.join("secret.png");
        let dotted = icons.join("../secret.png").display().to_string();
        let icon_dirs = [icons];
        for icon in [
            "../secret",
            "../secret.png",
            "../../etc/passwd",
            "sub/secret",
            "..",
            ".png",
            "",
            dotted.as_str(),
            // An absolute path names a PNG file, by its extension.
            secret.with_extension("").display().to_string().as_str(),
        ] {
            assert!(
                find_icon(icon, &icon_dirs, true, &Trust::default()).is_none(),
                "{icon}"
            );
        }
        assert!(
            find_icon(
                &secret.display().to_string(),
                &icon_dirs,
                true,
                &Trust::default()
            )
            .is_some()
        );
    }

    #[test]
    fn broken_huge_and_special_icon_files_are_refused_without_waiting() {
        let dir = Dir::new("icon-refused");
        let write = |name: &str, bytes: &[u8]| fs::write(dir.0.join(name), bytes).expect("writes");
        write("corrupt.png", b"\x89PNG\r\n\x1a\nnot a png at all");
        write("text.png", b"hello");
        let mut truncated = png(32, 32);
        truncated.truncate(truncated.len() / 2);
        write("truncated.png", &truncated);
        // Small files, but too large an image once decoded.
        write("wide.png", &png(MAX_ICON_SIDE + 1, 1));
        write("tall.png", &png(1, 4096));
        let mut padded = png(8, 8);
        padded.resize(usize::try_from(MAX_ICON_BYTES).expect("fits") + 1, 0);
        write("padded.png", &padded);
        fs::create_dir_all(dir.0.join("folder.png")).expect("mkdir");
        let made = std::process::Command::new("mkfifo")
            .arg(dir.0.join("fifo.png"))
            .status()
            .expect("mkfifo runs");
        assert!(made.success());
        write("fine.png", &png(MAX_ICON_SIDE, MAX_ICON_SIDE));

        let icon_dirs = vec![dir.0.clone()];
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let found: Vec<(&str, bool)> = [
                "corrupt",
                "text",
                "truncated",
                "wide",
                "tall",
                "padded",
                "folder",
                "fifo",
                "fine",
            ]
            .into_iter()
            .map(|name| {
                (
                    name,
                    find_icon(name, &icon_dirs, true, &Trust::default()).is_some(),
                )
            })
            .collect();
            let _ = sender.send(found);
        });
        let found = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("a FIFO never holds up finding icons");
        let accepted: Vec<&str> = found
            .into_iter()
            .filter_map(|(name, ok)| ok.then_some(name))
            .collect();
        assert_eq!(accepted, ["fine"]);
    }

    #[test]
    fn untrusted_entries_refuse_absolute_and_symlink_icons_and_ignore_try_exec() {
        use std::os::unix::fs::MetadataExt;
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        // Use `/tmp` (canonicalized, world-traversable 1777) with explicit
        // 0755 permissions so `other_uid` checks actually reach `private.png`
        // and `sealed/` on macOS too (where `$TMPDIR` is 0700).
        let tmp = fs::canonicalize("/tmp").expect("canonicalizes /tmp");
        let root_path = tmp.join(format!("hotseat-untrusted-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root_path);
        let dir_real = root_path.join("entry");
        let outside_real = root_path.join("outside");
        fs::create_dir_all(&dir_real).expect("mkdir");
        fs::create_dir_all(&outside_real).expect("mkdir");
        for path in [&root_path, &dir_real, &outside_real] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let _cleanup = Cleanup(root_path);
        let my_uid = fs::metadata(&dir_real).expect("meta").uid();
        let other_uid = my_uid.wrapping_add(1);

        let real_icon = dir_real.join("app.png");
        let secret_icon = outside_real.join("secret.png");
        fs::write(&real_icon, png(32, 32)).expect("writes");
        fs::set_permissions(&real_icon, fs::Permissions::from_mode(0o644)).expect("chmod");
        fs::write(&secret_icon, png(32, 32)).expect("writes");
        std::os::unix::fs::symlink(&secret_icon, dir_real.join("link.png")).expect("symlink");

        // A private 0600 file and a private 0700 directory for DAC checks.
        let private_icon = dir_real.join("private.png");
        fs::write(&private_icon, png(32, 32)).expect("writes");
        fs::set_permissions(&private_icon, fs::Permissions::from_mode(0o600)).expect("chmod");
        let private_dir = dir_real.join("sealed");
        fs::create_dir_all(private_dir.join("pixmaps")).expect("mkdir");
        fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o700)).expect("chmod");
        let nested_icon = private_dir.join("pixmaps/hidden.png");
        fs::write(&nested_icon, png(32, 32)).expect("writes");
        fs::set_permissions(&nested_icon, fs::Permissions::from_mode(0o644)).expect("chmod");

        // Intermediate symlink ancestor (`share -> outside/tree`) and leaf
        // symlink icon dir (`leaf_link -> outside/tree/pixmaps`).
        let target_tree = outside_real.join("tree");
        let target_pixmaps = target_tree.join("pixmaps");
        fs::create_dir_all(&target_pixmaps).expect("mkdir");
        fs::set_permissions(&target_tree, fs::Permissions::from_mode(0o755)).expect("chmod");
        fs::set_permissions(&target_pixmaps, fs::Permissions::from_mode(0o755)).expect("chmod");
        let linked_icon = target_pixmaps.join("smuggled.png");
        fs::write(&linked_icon, png(32, 32)).expect("writes");
        fs::set_permissions(&linked_icon, fs::Permissions::from_mode(0o644)).expect("chmod");
        std::os::unix::fs::symlink(&target_tree, dir_real.join("share")).expect("symlink");
        std::os::unix::fs::symlink(&target_pixmaps, dir_real.join("leaf_link")).expect("symlink");

        let icon_dirs = vec![
            dir_real.clone(),
            dir_real.join("share/pixmaps"),
            dir_real.join("leaf_link"),
            private_dir.join("pixmaps"),
        ];
        let browser = OsStr::new("chromium");

        // Absolute Icon= paths are refused and TryExec= is ignored.
        let abs = format!(
            "[Desktop Entry]\nType=Application\nName=Abs\nExec=/usr/bin/true\n\
             TryExec=/nonexistent/root-only-probe\nIcon={}\n",
            secret_icon.display()
        );
        let parsed = parse_untrusted_entry("abs", &abs, &icon_dirs, browser, Some(my_uid))
            .expect("TryExec is ignored for untrusted entries");
        assert!(parsed.icon.is_none(), "absolute Icon= is never loaded");

        // Symlinked icon file, symlinked ancestor dir, and symlinked leaf dir
        // are all refused, with an owner to read as or without.
        for owner in [Some(my_uid), None] {
            for (id, icon) in [("sym-file", "link"), ("sym-ancestor", "smuggled")] {
                let text = format!(
                    "[Desktop Entry]\nType=Application\nName={id}\nExec=/usr/bin/true\nIcon={icon}\n"
                );
                let parsed =
                    parse_untrusted_entry(id, &text, &icon_dirs, browser, owner).expect("parses");
                assert!(parsed.icon.is_none(), "{id} must be refused for {owner:?}");
            }
        }

        // Non-world-readable icon file and 0700 ancestor directory are refused
        // when owner_uid is a different user.
        for (id, icon) in [("priv-file", "private"), ("priv-dir", "hidden")] {
            let text = format!(
                "[Desktop Entry]\nType=Application\nName={id}\nExec=/usr/bin/true\nIcon={icon}\n"
            );
            let parsed = parse_untrusted_entry(id, &text, &icon_dirs, browser, Some(other_uid))
                .expect("parses");
            assert!(parsed.icon.is_none(), "{id} must be refused for other uid");
        }

        // Plain regular icon inside a real world-readable directory loads for
        // both its owner and another uid (proving priv-file/priv-dir above
        // failed on their own modes, not on a temp ancestor).
        let ok = "[Desktop Entry]\nType=Application\nName=Ok\nExec=/usr/bin/true\nIcon=app\n";
        let parsed =
            parse_untrusted_entry("ok", ok, &icon_dirs, browser, Some(my_uid)).expect("parses");
        assert!(parsed.icon.is_some(), "regular icon loads for its owner");
        let parsed =
            parse_untrusted_entry("ok", ok, &icon_dirs, browser, Some(other_uid)).expect("parses");
        assert!(
            parsed.icon.is_some(),
            "world-readable icon loads for other uid"
        );
        let parsed = parse_untrusted_entry("ok", ok, &icon_dirs, browser, None).expect("parses");
        assert!(
            parsed.icon.is_some(),
            "a regular icon loads without an owner"
        );
    }

    #[test]
    fn an_entrys_mime_types_exec_and_no_display_are_kept() {
        let dir = Dir::new("mime");
        dir.entry(
            "viewer",
            &format!(
                "{}MimeType=Application/PDF; image/png;;bogus;image/png\nNoDisplay=true\n",
                app("Viewer", "viewer --open %U")
            ),
        )
        .entry(
            "gone",
            &format!("{}MimeType=text/plain;\nHidden=true\n", app("Gone", "gone")),
        );
        let apps = discover_apps(
            std::slice::from_ref(&dir.0),
            &[],
            OsStr::new(""),
            &Trust::default(),
        );
        assert_eq!(apps.len(), 1, "a Hidden entry is as if deleted");
        let viewer = &apps[0];
        assert_eq!(viewer.mime_types, ["application/pdf", "image/png"]);
        assert_eq!(viewer.exec_template.as_deref(), Some("viewer --open %U"));
        assert_eq!(args(viewer), ["--open"]);
        assert!(viewer.no_display);
        // A `NoDisplay` desktop shortcut is still no shortcut.
        let text = format!("{}NoDisplay=true\n", app("Viewer", "viewer"));
        assert_eq!(
            parse_untrusted_entry("viewer", &text, &[], OsStr::new(""), None),
            None
        );
    }

    #[test]
    fn a_window_finds_its_app_by_id_then_startup_wm_class_then_program() {
        let dir = Dir::new("wm-class");
        dir.entry(
            "org.example.Mail",
            &format!(
                "{}StartupWMClass=MailClient\n",
                app("Mail", "/opt/mail/mail-bin %U")
            ),
        )
        .entry("notes", &app("Notes", "/usr/bin/notes-app"))
        .entry(
            "mailclient",
            &app("Mail Helper", "/usr/bin/mailclient-helper"),
        );
        let apps = discover_apps(
            std::slice::from_ref(&dir.0),
            &[],
            OsStr::new(""),
            &Trust::default(),
        );
        let found = |app_id: &str| app_for_window(&apps, app_id).map(|app| app.id.as_str());
        assert_eq!(found("org.example.mail"), Some("org.example.Mail"));
        assert_eq!(
            found("MAILCLIENT"),
            Some("mailclient"),
            "a desktop file id comes first"
        );
        assert_eq!(found("notes-app"), Some("notes"), "by its program");
        assert_eq!(found("mail-bin"), Some("org.example.Mail"));
        assert_eq!(found("unknown"), None);

        let class_only: Vec<AppEntry> = apps
            .into_iter()
            .filter(|app| app.id != "mailclient")
            .collect();
        assert_eq!(
            app_for_window(&class_only, "mailclient").map(|app| app.id.as_str()),
            Some("org.example.Mail"),
            "by its StartupWMClass"
        );
    }

    /// The command that opens `path` in an app whose `Exec` is `exec`.
    fn opening(exec: &str, path: &str) -> Option<Vec<String>> {
        let text = app("My App", exec);
        let entry = parse_entry_inner("app", &text, &[], OsStr::new(""), true, &Trust::default())?;
        let (program, args) = entry.command_for_file(Path::new(path))?;
        Some(
            std::iter::once(program)
                .chain(args)
                .map(|arg| arg.into_string().expect("utf-8"))
                .collect(),
        )
    }

    #[test]
    fn a_file_is_one_argument_of_exec_and_never_meets_a_shell() {
        let spaced = "/home/seat/My Files/$HOME `x` 100%.md";
        let uri = "file:///home/seat/My%20Files/%24HOME%20%60x%60%20100%25.md";
        let open = |exec: &str| opening(exec, spaced).expect("opens");
        assert_eq!(open("edit %f"), ["edit", spaced]);
        assert_eq!(open("edit --new %F"), ["edit", "--new", spaced]);
        assert_eq!(open("view %u"), ["view", uri]);
        assert_eq!(open("view %U --x"), ["view", uri, "--x"]);
        assert_eq!(
            open("edit --file=%f"),
            ["edit", &format!("--file={spaced}")]
        );
        // Only the first file field code takes it; the rest go.
        assert_eq!(open("edit %f %u %F"), ["edit", spaced]);
        // Without one, the file comes last.
        assert_eq!(
            open("edit --title %c"),
            ["edit", "--title", "My App", spaced]
        );
        assert_eq!(open("edit 100%% %i %k"), ["edit", "100%", spaced]);
        assert_eq!(
            open(r#""/opt/My Editor/run" "\\$HOME" %f"#),
            ["/opt/My Editor/run", "$HOME", spaced]
        );
        assert_eq!(
            open("sh -c 'cat %f'"),
            ["sh", "-c", "'cat", &format!("{spaced}'")]
        );
        // The file never takes the program's place.
        assert_eq!(opening("%f --edit", spaced), None);
        assert_eq!(opening("edit%f", spaced), None);
        // The browser's made-up entry, with no `Exec`, takes it last.
        let browser = browser_entry(OsStr::new("/usr/bin/chromium"), &[], &Trust::default());
        let (program, args) = browser
            .command_for_file(Path::new("/a b.pdf"))
            .expect("opens");
        assert_eq!(
            (program, args),
            ("/usr/bin/chromium".into(), vec!["/a b.pdf".into()])
        );
    }

    #[test]
    fn the_app_containers_layers_come_before_the_images_own_directories() {
        let home = Path::new("/home/seat");
        let layers = Path::new("/run/hotseat-data/overlay");
        let shares = data_dirs_under(Some(layers));
        assert_eq!(
            applications_dirs(home, shares.clone()),
            [
                PathBuf::from("/home/seat/.local/share/applications"),
                layers.join("usr/upper/local/share/applications"),
                PathBuf::from("/usr/local/share/applications"),
                layers.join("usr/upper/share/applications"),
                PathBuf::from("/usr/share/applications"),
            ]
        );
        let icons = icon_dirs(home, shares);
        let position = |dir: PathBuf| icons.iter().position(|known| *known == dir);
        assert!(
            position(layers.join("usr/upper/share/icons/hicolor/64x64/apps"))
                < position(PathBuf::from("/usr/share/icons/hicolor/64x64/apps"))
        );
        assert!(position(layers.join("usr/upper/share/pixmaps")).is_some());
        assert_eq!(position(layers.join("usr/upper/local/share/pixmaps")), None);
        assert_eq!(
            applications_dirs(home, data_dirs_under(None)),
            [
                PathBuf::from("/home/seat/.local/share/applications"),
                PathBuf::from("/usr/local/share/applications"),
                PathBuf::from("/usr/share/applications"),
            ]
        );
        // Without a data disk there are no layers to read.
        if layers_root().symlink_metadata().is_err() {
            assert_eq!(
                default_dirs(home),
                applications_dirs(home, data_dirs_under(None))
            );
        }
    }

    #[test]
    fn nothing_in_the_home_or_the_layers_is_reached_through_a_link() {
        use std::os::unix::fs::symlink;

        let home = Dir::new("trust-home");
        let layers = Dir::new("trust-layers");
        let outside = Dir::new("trust-outside");
        let trust = Trust::new(vec![layers.0.clone(), home.0.clone()]);
        let mkdir = |path: &Path| fs::create_dir_all(path).expect("mkdir");
        let write = |path: &Path, bytes: &[u8]| fs::write(path, bytes).expect("writes");
        let link = |target: &Path, at: &Path| symlink(target, at).expect("symlink");

        // What a link may lead to: entries, icons and lists of its own.
        mkdir(&outside.0.join("applications"));
        mkdir(&outside.0.join("icons"));
        outside.entry("secret", &app("Secret", "secret"));
        write(
            &outside.0.join("applications/smuggled.desktop"),
            app("Smuggled", "smuggled").as_bytes(),
        );
        write(&outside.0.join("secret.png"), &png(16, 16));
        write(&outside.0.join("icons/smuggled.png"), &png(16, 16));
        write(
            &outside.0.join("mimeapps.list"),
            b"[Default Applications]\ntext/plain=secret.desktop\n",
        );
        write(
            &outside.0.join("mime.types"),
            b"application/x-secret secret\n",
        );

        // The user's applications: a real entry beside a linked one, a linked
        // folder, and an entry asking for a probe and an absolute icon.
        let apps_dir = home.0.join(".local/share/applications");
        mkdir(&apps_dir);
        let icons = home.0.join(".local/share/icons/hicolor/64x64/apps");
        mkdir(&icons);
        write(&icons.join("own.png"), &png(16, 16));
        link(&outside.0.join("secret.png"), &icons.join("linked.png"));
        let linked_icons = home.0.join(".local/share/linked-icons");
        link(&outside.0.join("icons"), &linked_icons);
        write(
            &apps_dir.join("calc.desktop"),
            with_icon("Calculator", "own").as_bytes(),
        );
        write(
            &apps_dir.join("linked-icon.desktop"),
            with_icon("Linked Icon", "linked").as_bytes(),
        );
        write(
            &apps_dir.join("smuggled-icon.desktop"),
            with_icon("Smuggled Icon", "smuggled").as_bytes(),
        );
        let probe = format!(
            "{}TryExec=/no/such/program\n",
            with_icon("Probe", &outside.0.join("secret.png").display().to_string())
        );
        write(&apps_dir.join("probe.desktop"), probe.as_bytes());
        link(
            &outside.0.join("secret.desktop"),
            &apps_dir.join("secret.desktop"),
        );
        link(&outside.0.join("applications"), &apps_dir.join("vendor"));
        // A linked folder on the way to an applications directory, in the
        // home and in the layers.
        link(&outside.0, &home.0.join(".local/linked"));
        mkdir(&layers.0.join("usr/upper"));
        link(&outside.0, &layers.0.join("usr/upper/local"));
        let dirs = [
            apps_dir.clone(),
            home.0.join(".local/linked/applications"),
            layers.0.join("usr/upper/local/applications"),
        ];
        let icon_dirs = [icons, linked_icons];

        let apps = discover_apps(&dirs, &icon_dirs, OsStr::new(""), &trust);
        let found: Vec<(&str, bool)> = apps
            .iter()
            .map(|app| (app.id.as_str(), app.icon.is_some()))
            .collect();
        assert_eq!(
            found,
            [
                ("calc", true),
                ("linked-icon", false),
                // `TryExec` isn't probed, nor an absolute icon read.
                ("probe", false),
                ("smuggled-icon", false),
            ]
        );
    }

    #[test]
    fn no_list_or_watch_in_the_home_or_the_layers_follows_a_link() {
        use std::os::unix::fs::symlink;

        let home = Dir::new("trust-lists-home");
        let layers = Dir::new("trust-lists-layers");
        let outside = Dir::new("trust-lists-outside");
        let trust = Trust::new(vec![layers.0.clone(), home.0.clone()]);
        let link = |target: &Path, at: &Path| symlink(target, at).expect("symlink");
        fs::create_dir_all(outside.0.join("applications")).expect("mkdir");
        fs::write(
            outside.0.join("mimeapps.list"),
            "[Default Applications]\ntext/plain=secret.desktop\n",
        )
        .expect("writes");
        fs::write(
            outside.0.join("mime.types"),
            "application/x-secret secret\n",
        )
        .expect("writes");
        let apps_dir = home.0.join(".local/share/applications");
        fs::create_dir_all(&apps_dir).expect("mkdir");
        link(&outside.0, &home.0.join(".local/linked"));
        fs::create_dir_all(layers.0.join("usr/upper")).expect("mkdir");
        link(&outside.0, &layers.0.join("usr/upper/local"));
        let dirs = [
            apps_dir,
            home.0.join(".local/linked/applications"),
            layers.0.join("usr/upper/local/applications"),
        ];

        // Lists: a linked `mimeapps.list` in `.config`, and lists and tables
        // below a linked folder in the layers.
        fs::create_dir_all(home.0.join(".config")).expect("mkdir");
        link(
            &outside.0.join("mimeapps.list"),
            &home.0.join(".config/mimeapps.list"),
        );
        link(&outside.0, &layers.0.join("etc"));
        let lists = [
            home.0.join(".config/mimeapps.list"),
            layers.0.join("etc/mimeapps.list"),
        ];
        assert_eq!(MimeApps::load(&lists, &trust), MimeApps::default());
        let types = MimeApps::default().with_mime_types(&[layers.0.join("etc/mime.types")], &trust);
        assert_eq!(types.mime_type(Path::new("a.secret")), None);
        // The same files, trusted, are read.
        let trusted = Trust::default();
        assert_ne!(MimeApps::load(&lists, &trusted), MimeApps::default());
        assert!(
            trust
                .read_text(&outside.0.join("mime.types"), 1024)
                .is_some()
        );

        // Nothing is watched through a link, in the home or the layers.
        fs::create_dir_all(outside.0.join("applications/vendor")).expect("mkdir");
        for (home, dirs) in [(&home, &dirs[..2]), (&layers, &dirs[2..])] {
            let sources = AppSources {
                home: home.0.clone(),
                dirs: dirs.to_vec(),
                ..AppSources::default()
            };
            assert_eq!(sources.watched(), dirs);
        }
        // Nor does a watch on them: what is behind the links changes
        // unseen.
        #[cfg(target_os = "linux")]
        {
            let mut watch = crate::watch::DirWatch::new();
            watch.set_paths(dirs.to_vec());
            fs::write(outside.0.join("applications/smuggled.desktop"), "").expect("writes");
            fs::write(outside.0.join("applications/vendor/x.desktop"), "").expect("writes");
            let wait = std::time::Duration::from_millis(100);
            assert!(!crate::watch::tests::readable(&watch, wait));
        }
    }

    #[test]
    fn the_images_own_entries_may_be_links_probe_and_name_absolute_icons() {
        use std::os::unix::fs::symlink;

        let image = Dir::new("trust-image");
        let packages = Dir::new("trust-packages");
        packages.entry("office", &app("Office", "soffice"));
        fs::write(packages.0.join("office.png"), png(16, 16)).expect("writes");
        symlink(
            packages.0.join("office.desktop"),
            image.0.join("office.desktop"),
        )
        .expect("symlink");
        let icon = packages.0.join("office.png").display().to_string();
        image
            .entry("absolute", &with_icon("Absolute", &icon))
            .entry(
                "probe",
                &format!("{}TryExec=/no/such/program\n", app("Probe", "probe")),
            );
        let apps = discover_apps(
            std::slice::from_ref(&image.0),
            &[],
            OsStr::new(""),
            &Trust::default(),
        );
        let found: Vec<(&str, bool)> = apps
            .iter()
            .map(|app| (app.id.as_str(), app.icon.is_some()))
            .collect();
        assert_eq!(found, [("absolute", true), ("office", false)]);
        // Below an untrusted root, neither the link nor the icon is taken.
        let untrusted = Trust::new(vec![image.0.clone()]);
        let apps = discover_apps(
            std::slice::from_ref(&image.0),
            &[],
            OsStr::new(""),
            &untrusted,
        );
        let found: Vec<(&str, bool)> = apps
            .iter()
            .map(|app| (app.id.as_str(), app.icon.is_some()))
            .collect();
        assert_eq!(found, [("absolute", false), ("probe", false)]);
    }
    #[test]
    fn a_whiteout_hides_the_entry_its_layer_deleted() {
        let upper = Dir::new("whiteout-upper");
        let lower = Dir::new("whiteout-lower");
        lower
            .entry("removed", &app("Removed", "removed"))
            .entry("kept", &app("Kept", "kept"));
        // Only root may make the `0,0` character device overlayfs leaves.
        let made = std::process::Command::new("mknod")
            .arg(upper.0.join("removed.desktop"))
            .args(["c", "0", "0"])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        let apps = discover_apps(
            &[upper.0.clone(), lower.0.clone()],
            &[],
            OsStr::new(""),
            &Trust::default(),
        );
        let names: Vec<&str> = apps.iter().map(|app| app.name.as_str()).collect();
        if made {
            assert_eq!(names, ["Kept"]);
        } else {
            assert_eq!(names, ["Kept", "Removed"]);
        }
    }

    #[test]
    fn the_sources_watch_every_folder_apps_are_read_from() {
        let dir = Dir::new("watched");
        fs::create_dir_all(dir.0.join("vendor/deeper")).expect("vendor");
        fs::write(dir.0.join("calc.desktop"), app("Calculator", "galculator")).expect("writes");
        let sources = AppSources {
            dirs: vec![dir.0.clone(), dir.0.join("missing")],
            icon_dirs: vec![dir.0.join("icons")],
            mimeapps: vec![dir.0.join("mimeapps.list")],
            mime_types: vec![dir.0.join("mime.types")],
            ..AppSources::default()
        };
        assert_eq!(
            sources.watched(),
            [
                dir.0.clone(),
                dir.0.join("missing"),
                dir.0.join("icons"),
                dir.0.join("mimeapps.list"),
                dir.0.join("mime.types"),
                dir.0.join("vendor"),
                dir.0.join("vendor/deeper"),
            ]
        );
    }

    #[test]
    fn high_res_zero_by_zero_and_unlisted_hicolor_icons_are_found() {
        let dir = Dir::new("hicolor-sizes");
        let hicolor = dir.0.join("icons/hicolor");
        for rel in [
            "1024x1024/apps",
            "0x0/apps",
            "192x192/apps",
            "scalable/apps",
        ] {
            fs::create_dir_all(hicolor.join(rel)).expect("mkdir");
        }
        fs::write(hicolor.join("1024x1024/apps/hi.png"), png(1024, 1024)).expect("writes");
        fs::write(hicolor.join("0x0/apps/zero.png"), png(512, 512)).expect("writes");
        fs::write(hicolor.join("192x192/apps/mid.png"), png(192, 192)).expect("writes");

        let icon_dirs: Vec<PathBuf> = ICON_SIZES
            .iter()
            .map(|size| hicolor.join(size).join("apps"))
            .collect();
        let stored = u32::try_from(crate::ui::icons::STORED_ICON).expect("fits");
        for name in ["hi", "zero", "mid"] {
            let icon = find_icon(name, &icon_dirs, false, &Trust::new(vec![dir.0.clone()]))
                .unwrap_or_else(|| panic!("{name} icon found"));
            assert_eq!((icon.width(), icon.height()), (stored, stored), "{name}");
        }
        // Unlisted `hicolor` size folders and their `apps` subdirectories are watched.
        let sources = AppSources {
            home: dir.0.clone(),
            icon_dirs,
            ..AppSources::default()
        };
        let watched = sources.watched();
        assert!(watched.contains(&hicolor.join("192x192")));
        assert!(watched.contains(&hicolor.join("192x192/apps")));
    }

    #[test]
    fn installed_package_absolute_and_symlinked_icons_resolve_through_layers_safely() {
        use std::os::unix::fs::symlink;

        let layers = Dir::new("pkg-layers");
        let outside = Dir::new("pkg-outside");
        let opt_app = layers.0.join("opt/upper/MyApp");
        let pixmaps = layers.0.join("usr/upper/share/pixmaps");
        let usr_lib = layers.0.join("usr/upper/lib/myapp");
        for d in [&opt_app, &pixmaps, &usr_lib] {
            fs::create_dir_all(d).expect("mkdir");
        }
        fs::write(opt_app.join("icon.png"), png(64, 64)).expect("writes");
        fs::write(usr_lib.join("rel.png"), png(48, 48)).expect("writes");
        fs::write(outside.0.join("secret.png"), png(32, 32)).expect("writes");

        // Absolute symlink inside `usr/upper/share/pixmaps` -> `/opt/MyApp/icon.png`.
        symlink("/opt/MyApp/icon.png", pixmaps.join("linked.png")).expect("symlink");
        // Relative symlink inside `usr/upper/share/pixmaps` -> `../../lib/myapp/rel.png`.
        symlink("../../lib/myapp/rel.png", pixmaps.join("rel-linked.png")).expect("symlink");
        // Symlink escaping outside `/usr` & `/opt` must be refused.
        symlink(outside.0.join("secret.png"), pixmaps.join("escape.png")).expect("symlink");
        // Chained 2-hop symlink must be refused.
        symlink("/usr/share/pixmaps/linked.png", pixmaps.join("chain.png")).expect("symlink");

        let trust = Trust::new(vec![layers.0.clone()]);
        let icon_dirs = vec![pixmaps];

        // Direct absolute path under `/opt` resolves through `layers/opt/upper`.
        let opt_icon = find_icon_with_layers(
            "/opt/MyApp/icon.png",
            &icon_dirs,
            false,
            &trust,
            Some(&layers.0),
        );
        assert!(opt_icon.is_some(), "/opt icon resolves via opt/upper");

        // Symlinked theme icons resolving within `/opt` and `/usr/lib` succeed.
        assert!(
            find_icon_with_layers("linked", &icon_dirs, false, &trust, Some(&layers.0)).is_some()
        );
        assert!(
            find_icon_with_layers("rel-linked", &icon_dirs, false, &trust, Some(&layers.0))
                .is_some()
        );

        // Escape symlink, chained symlink, and arbitrary absolute paths are refused.
        assert!(
            find_icon_with_layers("escape", &icon_dirs, false, &trust, Some(&layers.0)).is_none()
        );
        assert!(
            find_icon_with_layers("chain", &icon_dirs, false, &trust, Some(&layers.0)).is_none()
        );
        assert!(
            find_icon_with_layers(
                &outside.0.join("secret.png").display().to_string(),
                &icon_dirs,
                false,
                &trust,
                Some(&layers.0),
            )
            .is_none()
        );
    }

    #[test]
    fn portable_bundle_icon_finds_standard_layouts_and_refuses_shared_dirs_and_links() {
        use std::os::unix::fs::symlink;

        let home = Dir::new("bundle-home");
        let outside = Dir::new("bundle-outside");
        fs::write(outside.0.join("secret.png"), png(64, 64)).expect("writes");

        // 1. XUL/Gecko-style portable tarball picks 128px over 16px.
        let browser = home.0.join("Downloads/portable-browser");
        let default_icons = browser.join("browser/chrome/icons/default");
        fs::create_dir_all(&default_icons).expect("mkdir");
        fs::write(default_icons.join("default16.png"), png(16, 16)).expect("writes");
        fs::write(default_icons.join("default128.png"), png(128, 128)).expect("writes");
        let icon = bundle_icon_with_layers(
            &browser.join("portable-browser-bin"),
            "portable-browser",
            &home.0,
            None,
            None,
        )
        .expect("browser bundle icon");
        assert_eq!((icon.width(), icon.height()), (128, 128));

        // 2. AppDir `.DirIcon` (SVG) works without extension.
        let appdir = home.0.join("Downloads/MyTool.AppDir");
        fs::create_dir_all(&appdir).expect("mkdir");
        fs::write(
            appdir.join(".DirIcon"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><rect width="32" height="32" fill="blue"/></svg>"#,
        )
        .expect("writes");
        assert!(
            bundle_icon_with_layers(&appdir.join("AppRun"), "mytool", &home.0, None, None)
                .is_some()
        );

        // 3. Prefix tarball `<bundle>/bin/<exe>` + `<bundle>/share/icons/hicolor/...`.
        let prefix = home.0.join("Downloads/myeditor");
        fs::create_dir_all(prefix.join("bin")).expect("mkdir");
        fs::create_dir_all(prefix.join("share/icons/hicolor/64x64/apps")).expect("mkdir");
        fs::write(
            prefix.join("share/icons/hicolor/64x64/apps/myeditor.png"),
            png(64, 64),
        )
        .expect("writes");
        assert!(
            bundle_icon_with_layers(&prefix.join("bin/myeditor"), "", &home.0, None, None)
                .is_some()
        );

        // 4. Shared user dir (`~/Downloads`) is never treated as an app bundle.
        fs::write(home.0.join("Downloads/icon.png"), png(64, 64)).expect("writes");
        assert!(
            bundle_icon_with_layers(
                &home.0.join("Downloads/random-tool"),
                "random-tool",
                &home.0,
                None,
                None,
            )
            .is_none()
        );

        // 5. Executable outside `home`, `/usr`, `/opt` is refused.
        assert!(
            bundle_icon_with_layers(&outside.0.join("app"), "secret", &home.0, None, None,)
                .is_none()
        );

        // 6. Symlink inside user's bundle pointing outside is refused.
        let evil = home.0.join("Downloads/evil-bundle");
        fs::create_dir_all(&evil).expect("mkdir");
        symlink(outside.0.join("secret.png"), evil.join(".DirIcon")).expect("symlink");
        assert!(bundle_icon_with_layers(&evil.join("evil"), "evil", &home.0, None, None).is_none());

        // 7. `executable_bundle_icon` matches main executable, not helpers.
        assert!(executable_bundle_icon(&browser, "portable-browser", &home.0, None).is_some());
        assert!(executable_bundle_icon(&browser, "updater", &home.0, None).is_none());
        assert!(executable_bundle_icon(&browser, "portable-browser-bin", &home.0, None).is_none());
        assert!(executable_bundle_icon(&appdir, "AppRun", &home.0, None).is_some());

        // 8. Non-plain `..` traversal and directories outside `home`/`/usr`/`/opt` are refused.
        assert!(
            bundle_icon_with_layers(
                Path::new("/opt/../../tmp/evil/app"),
                "app",
                &home.0,
                None,
                None,
            )
            .is_none()
        );
        assert!(executable_bundle_icon(&outside.0, "secret", &home.0, None).is_none());

        // 9. Corrupt higher-ranked SVG in `chrome/icons/default` falls through to valid PNG.
        let fallthrough = home.0.join("Downloads/fallthrough");
        let ft_icons = fallthrough.join("chrome/icons/default");
        fs::create_dir_all(&ft_icons).expect("mkdir");
        fs::write(ft_icons.join("broken.svg"), b"not valid svg").expect("writes");
        fs::write(ft_icons.join("default64.png"), png(64, 64)).expect("writes");
        let icon = bundle_icon_with_layers(
            &fallthrough.join("fallthrough"),
            "fallthrough",
            &home.0,
            None,
            None,
        )
        .expect("falls through to valid PNG");
        assert_eq!((icon.width(), icon.height()), (64, 64));
    }

    #[test]
    fn package_icons_enforce_world_read_and_traverse_0700_layers_root() {
        use std::os::unix::fs::PermissionsExt;

        let layers = Dir::new("pkg-dac");
        let opt_upper = layers.0.join("opt/upper");
        let app_dir = opt_upper.join("VendorApp");
        fs::create_dir_all(&app_dir).expect("mkdir");
        let public_icon = app_dir.join("icon.png");
        let private_icon = app_dir.join("secret.png");
        fs::write(&public_icon, png(64, 64)).expect("writes");
        fs::write(&private_icon, png(64, 64)).expect("writes");
        fs::set_permissions(&public_icon, fs::Permissions::from_mode(0o644)).expect("chmod");
        fs::set_permissions(&private_icon, fs::Permissions::from_mode(0o600)).expect("chmod");
        fs::set_permissions(&opt_upper, fs::Permissions::from_mode(0o755)).expect("chmod");
        fs::set_permissions(&app_dir, fs::Permissions::from_mode(0o755)).expect("chmod");
        // Live Seat sets `layers_root()` to `0o700` while upperdirs are `0o755`.
        fs::set_permissions(&layers.0, fs::Permissions::from_mode(0o700)).expect("chmod");

        let trust = Trust::new(vec![layers.0.clone()]);
        // Untrusted absolute package icon enforces `OTHER_READ` even with `owner_uid = None`.
        assert!(
            find_icon_with_layers(
                "/opt/VendorApp/icon.png",
                &[],
                false,
                &trust,
                Some(&layers.0)
            )
            .is_some()
        );
        assert!(
            find_icon_with_layers(
                "/opt/VendorApp/secret.png",
                &[],
                false,
                &trust,
                Some(&layers.0),
            )
            .is_none()
        );

        // Non-owner UID (`65534`) still reaches `0o755` `opt/upper` through
        // `0o700` `layers_root`, while `0o600` private files stay refused.
        let other_uid = Some(65_534);
        assert!(
            bundle_icon_with_layers(
                Path::new("/opt/VendorApp/vendorapp"),
                "vendorapp",
                Path::new("/home/seat"),
                Some(&layers.0),
                other_uid,
            )
            .is_some()
        );
        assert!(
            find_icon_with_layers(
                "/opt/VendorApp/secret.png",
                &[],
                false,
                &Trust::nothing(other_uid),
                Some(&layers.0),
            )
            .is_none()
        );

        // Restore permissions so `Dir::drop` cleans up cleanly.
        let _ = fs::set_permissions(&layers.0, fs::Permissions::from_mode(0o755));
        let _ = fs::set_permissions(&private_icon, fs::Permissions::from_mode(0o644));
    }
}
