//! Which apps open a file, as the `FreeDesktop` specifications have it: the
//! file's MIME type from its name, the apps whose desktop entries declare
//! it in `MimeType`, and the choices of the [MIME Applications Associations]
//! specification's `mimeapps.list` files.
//!
//! The file's type comes from its extension alone, through a table of the
//! everyday types and then `/etc/mime.types`: a file is never opened or
//! sniffed to tell, so naming a file costs nothing and reads nothing of
//! it. A type's broader types, its `type/*` and the `text/plain` every
//! text format is a kind of (as `shared-mime-info` subclasses them), find
//! the apps that open any text or any image.
//!
//! A default app the person picks is written to their own
//! `mimeapps.list`, the most important one, so it wins over the system's.
//!
//! [MIME Applications Associations]: https://specifications.freedesktop.org/mime-apps-spec/latest/

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::fchown;
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, Mode, OFlags, fstat, mkdirat, openat, renameat, unlinkat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::apps::{self, AppEntry, Trust};

/// The largest `mimeapps.list` or `mime.types` read.
const MAX_LIST_LEN: u64 = 256 * 1024;
/// Each `mimeapps.list` file's name, in a configuration or applications
/// directory.
const MIMEAPPS_LIST: &str = "mimeapps.list";
/// The user's configuration directory in their home, made the user's
/// alone when it isn't there yet, and the file a new list is written to
/// before it replaces the last.
const CONFIG_DIR: &str = ".config";
const CONFIG_MODE: Mode = Mode::from_raw_mode(0o700);
const MIMEAPPS_TEMP: &str = ".mimeapps.list.tmp";
const LIST_MODE: Mode = Mode::from_raw_mode(0o644);
/// The groups of a `mimeapps.list` a chosen default changes.
const DEFAULTS_GROUP: &str = "Default Applications";
const REMOVED_GROUP: &str = "Removed Associations";
/// The longest desktop file id written.
const MAX_APP_ID_LEN: usize = 255;
/// Where the system's extension table is, below its writable layer.
const MIME_TYPES: &str = "mime.types";
/// The type every text format is a kind of.
const TEXT_PLAIN: &str = "text/plain";
/// The everyday files' types by extension, lowercase: IANA's names, or
/// `shared-mime-info`'s where IANA has none.
const EXTENSIONS: &[(&str, &str)] = &[
    // Documents.
    ("pdf", "application/pdf"),
    ("epub", "application/epub+zip"),
    ("rtf", "application/rtf"),
    ("odt", "application/vnd.oasis.opendocument.text"),
    ("ods", "application/vnd.oasis.opendocument.spreadsheet"),
    ("odp", "application/vnd.oasis.opendocument.presentation"),
    ("odg", "application/vnd.oasis.opendocument.graphics"),
    ("doc", "application/msword"),
    (
        "docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    ("xls", "application/vnd.ms-excel"),
    (
        "xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    ("ppt", "application/vnd.ms-powerpoint"),
    (
        "pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    // Text and data.
    ("txt", "text/plain"),
    ("text", "text/plain"),
    ("log", "text/x-log"),
    ("md", "text/markdown"),
    ("markdown", "text/markdown"),
    ("html", "text/html"),
    ("htm", "text/html"),
    ("xhtml", "application/xhtml+xml"),
    ("css", "text/css"),
    ("csv", "text/csv"),
    ("tsv", "text/tab-separated-values"),
    ("json", "application/json"),
    ("yaml", "application/yaml"),
    ("yml", "application/yaml"),
    ("toml", "application/toml"),
    ("xml", "application/xml"),
    ("ics", "text/calendar"),
    ("vcf", "text/vcard"),
    ("eml", "message/rfc822"),
    // Code.
    ("rs", "text/rust"),
    ("py", "text/x-python"),
    ("js", "text/javascript"),
    ("mjs", "text/javascript"),
    ("jsx", "text/javascript"),
    ("ts", "text/x-typescript"),
    ("tsx", "text/x-typescript"),
    ("c", "text/x-csrc"),
    ("h", "text/x-chdr"),
    ("cc", "text/x-c++src"),
    ("cpp", "text/x-c++src"),
    ("cxx", "text/x-c++src"),
    ("hpp", "text/x-c++hdr"),
    ("go", "text/x-go"),
    ("java", "text/x-java"),
    ("sh", "application/x-shellscript"),
    ("bash", "application/x-shellscript"),
    ("sql", "application/sql"),
    // Images.
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("avif", "image/avif"),
    ("svg", "image/svg+xml"),
    ("bmp", "image/bmp"),
    ("ico", "image/vnd.microsoft.icon"),
    ("tif", "image/tiff"),
    ("tiff", "image/tiff"),
    ("heic", "image/heic"),
    ("tga", "image/x-tga"),
    ("pnm", "image/x-portable-anymap"),
    ("pbm", "image/x-portable-bitmap"),
    ("pgm", "image/x-portable-graymap"),
    ("ppm", "image/x-portable-pixmap"),
    ("pam", "image/x-portable-arbitrarymap"),
    ("qoi", "image/qoi"),
    ("hdr", "image/vnd.radiance"),
    ("dds", "image/vnd.ms-dds"),
    ("ff", "image/x-farbfeld"),
    // Audio.
    ("mp3", "audio/mpeg"),
    ("ogg", "audio/ogg"),
    ("oga", "audio/ogg"),
    ("opus", "audio/opus"),
    ("wav", "audio/wav"),
    ("flac", "audio/flac"),
    ("m4a", "audio/mp4"),
    ("aac", "audio/aac"),
    // Video.
    ("mp4", "video/mp4"),
    ("m4v", "video/mp4"),
    ("webm", "video/webm"),
    ("mkv", "video/x-matroska"),
    ("mov", "video/quicktime"),
    ("avi", "video/x-msvideo"),
    ("ogv", "video/ogg"),
    // Archives.
    ("zip", "application/zip"),
    ("tar", "application/x-tar"),
    ("gz", "application/gzip"),
    ("tgz", "application/x-compressed-tar"),
    ("xz", "application/x-xz"),
    ("txz", "application/x-xz-compressed-tar"),
    ("zst", "application/zstd"),
    ("tzst", "application/x-zstd-compressed-tar"),
    ("bz2", "application/x-bzip2"),
    ("tbz2", "application/x-bzip-compressed-tar"),
    ("7z", "application/x-7z-compressed"),
    ("rar", "application/vnd.rar"),
    // Packages.
    ("deb", "application/vnd.debian.binary-package"),
    // Fonts.
    ("ttf", "font/ttf"),
    ("otf", "font/otf"),
    ("woff", "font/woff"),
    ("woff2", "font/woff2"),
];
/// Compressed tar archives, whose two extensions name another type than
/// their last does, as `shared-mime-info` has them.
const COMPRESSED_TARS: &[(&str, &str)] = &[
    (".tar.gz", "application/x-compressed-tar"),
    (".tar.zst", "application/x-zstd-compressed-tar"),
    (".tar.xz", "application/x-xz-compressed-tar"),
    (".tar.bz2", "application/x-bzip-compressed-tar"),
];
/// The types outside `text/` that are text, which `shared-mime-info`
/// subclasses from `text/plain`; `+xml` and `+json` types are too.
const TEXTUAL: &[&str] = &[
    "application/json",
    "application/yaml",
    "application/toml",
    "application/xml",
    "application/x-shellscript",
    "application/sql",
    "application/javascript",
    "message/rfc822",
];

/// The desktop file ids of the built-in Image Viewer, Text Editor and
/// Package Installer, which their windows take as app ids too, and of the
/// archive extractor.
pub const IMAGE_VIEWER: &str = "hotseat-image";
pub const TEXT_EDITOR: &str = "hotseat-editor";
pub const PACKAGE_INSTALLER: &str = "hotseat-deb";
pub const ARCHIVE_EXTRACTOR: &str = "hotseat-archive";

/// The MIME type of the file at `path`, by its extension in the everyday
/// table, lowercase; the file isn't read.
#[must_use]
pub fn mime_type_for(path: &Path) -> Option<String> {
    let name = path.file_name()?.as_encoded_bytes();
    let compressed_tar = COMPRESSED_TARS.iter().find(|(suffix, _)| {
        name.len() > suffix.len()
            && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
    });
    if let Some(&(_, mime)) = compressed_tar {
        return Some(mime.to_owned());
    }
    let extension = extension(path)?;
    EXTENSIONS
        .iter()
        .find(|(known, _)| *known == extension)
        .map(|&(_, mime)| mime.to_owned())
}

/// Whether the file at `path` is text by its type: any `text/` type, and
/// the types outside it that are text ([`TEXTUAL`], `+xml`, `+json`).
#[must_use]
pub fn is_text(path: &Path) -> bool {
    mime_type_for(path).is_some_and(|mime| is_textual(&mime))
}

/// Whether `mime` is a kind of `text/plain`, as `shared-mime-info`
/// subclasses it.
fn is_textual(mime: &str) -> bool {
    mime.starts_with("text/")
        || TEXTUAL.contains(&mime)
        || mime.ends_with("+xml")
        || mime.ends_with("+json")
}

/// `path`'s extension, lowercase.
fn extension(path: &Path) -> Option<String> {
    Some(path.extension()?.to_str()?.to_ascii_lowercase())
}

/// Whether `mime` is a lowercase `type/subtype`, or `type/*`, of the
/// characters RFC 6838 allows in their names.
#[must_use]
pub fn is_valid(mime: &str) -> bool {
    let name = |part: &str| {
        part.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
            && part.len() <= 127
            && part
                .chars()
                .all(|c| c.is_ascii_digit() || c.is_ascii_lowercase() || "!#$&-^_.+".contains(c))
    };
    mime.split_once('/')
        .is_some_and(|(kind, subtype)| name(kind) && (subtype == "*" || name(subtype)))
}

/// The MIME types of a desktop entry's `MimeType` value: separated by
/// semicolons, trimmed and lowercased, each once; what isn't a type is
/// left out.
#[must_use]
pub fn parse_mime_types(value: &str) -> Vec<String> {
    let mut types: Vec<String> = Vec::new();
    for mime in value
        .split(';')
        .map(|part| part.trim().to_ascii_lowercase())
    {
        if is_valid(&mime) && !types.contains(&mime) {
            types.push(mime);
        }
    }
    types
}

/// `mime`'s broader types, closest first: its `type/*`, then the
/// `text/plain` a text format is a kind of.
fn broader(mime: &str) -> Vec<String> {
    let mut types = Vec::new();
    if let Some((kind, subtype)) = mime.split_once('/')
        && subtype != "*"
    {
        types.push(format!("{kind}/*"));
    }
    if is_textual(mime) && mime != TEXT_PLAIN && !types.iter().any(|known| known == TEXT_PLAIN) {
        types.push(TEXT_PLAIN.to_owned());
    }
    types
}

/// Where the `mimeapps.list` files are, most important first, as the
/// specification orders them: the user's configuration, the system's
/// (its writable layer's first), then one in each of `apps_dirs`, the
/// applications directories in their own order
/// ([`crate::apps::default_dirs`]).
#[must_use]
pub fn mimeapps_paths(home: &Path, apps_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths = vec![home.join(".config").join(MIMEAPPS_LIST)];
    paths.extend(
        apps::system_config_dirs()
            .iter()
            .map(|dir| dir.join(MIMEAPPS_LIST)),
    );
    paths.extend(apps_dirs.iter().map(|dir| dir.join(MIMEAPPS_LIST)));
    paths
}

/// [`mimeapps_paths`] for the default applications directories.
#[must_use]
pub fn default_mimeapps_paths(home: &Path) -> Vec<PathBuf> {
    mimeapps_paths(home, &apps::default_dirs(home))
}

/// Where the system's extension tables are: its writable layer's first.
#[must_use]
pub fn default_mime_types_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = apps::system_config_dirs()
        .iter()
        .filter_map(|dir| dir.parent().map(|etc| etc.join(MIME_TYPES)))
        .collect();
    paths.dedup();
    paths
}

/// A `mimeapps.list` group.
#[derive(Debug, Clone, Copy)]
enum Group {
    Defaults,
    Added,
    Removed,
}

/// The associations of `mimeapps.list` files, merged as the
/// specification says, and the extensions of `mime.types` files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MimeApps {
    /// `[Default Applications]`: by type, desktop file ids, most preferred
    /// first.
    defaults: HashMap<String, Vec<String>>,
    /// `[Added Associations]`: by type, ids that open it besides those
    /// declaring it.
    added: HashMap<String, Vec<String>>,
    /// `[Removed Associations]`: by type, ids that don't open it though
    /// they declare it.
    removed: HashMap<String, Vec<String>>,
    /// Extensions `mime.types` names, lowercase, and their types.
    extensions: HashMap<String, String>,
}

impl MimeApps {
    /// The associations of the `mimeapps.list` at each of `paths`, most
    /// important first ([`mimeapps_paths`]): a file's defaults and added
    /// associations come after a more important one's, and the more
    /// important file's removed associations hide them. A missing or
    /// oversized file is skipped, as is one `trust` reaches only through a
    /// link.
    #[must_use]
    pub fn load(paths: &[PathBuf], trust: &Trust) -> Self {
        let mut merged = Self::default();
        for path in paths {
            if let Some(text) = trust.read_text(path, MAX_LIST_LEN) {
                merged.merge_less_important(Self::parse(&text));
            }
        }
        merged
    }

    /// One `mimeapps.list` file's associations. Ids are kept without
    /// `.desktop`, and lines of unknown groups or that name no type are
    /// skipped.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut apps = Self::default();
        let mut group = None;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(name) = line
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
            {
                group = match name {
                    "Default Applications" => Some(Group::Defaults),
                    "Added Associations" => Some(Group::Added),
                    "Removed Associations" => Some(Group::Removed),
                    _ => None,
                };
                continue;
            }
            let (Some(group), Some((key, value))) = (group, line.split_once('=')) else {
                continue;
            };
            let mime = key.trim().to_ascii_lowercase();
            if !is_valid(&mime) {
                continue;
            }
            let list = apps.group(group).entry(mime).or_default();
            for id in value.split(';').filter_map(app_id) {
                if !list.contains(&id) {
                    list.push(id);
                }
            }
        }
        apps
    }

    /// Adds the extensions of the `mime.types` at each of `paths`, most
    /// important first: an extension takes the first type naming it. Each
    /// is read as `trust` says.
    #[must_use]
    pub fn with_mime_types(mut self, paths: &[PathBuf], trust: &Trust) -> Self {
        for text in paths
            .iter()
            .filter_map(|path| trust.read_text(path, MAX_LIST_LEN))
        {
            for line in text.lines() {
                let mut fields = line.split_whitespace();
                let Some(mime) = fields.next().map(str::to_ascii_lowercase) else {
                    continue;
                };
                if mime.starts_with('#') || !is_valid(&mime) || mime.ends_with("/*") {
                    continue;
                }
                for extension in fields {
                    self.extensions
                        .entry(extension.to_ascii_lowercase())
                        .or_insert_with(|| mime.clone());
                }
            }
        }
        self
    }

    fn group(&mut self, group: Group) -> &mut HashMap<String, Vec<String>> {
        match group {
            Group::Defaults => &mut self.defaults,
            Group::Added => &mut self.added,
            Group::Removed => &mut self.removed,
        }
    }

    /// Adds a less important file's associations after these.
    fn merge_less_important(&mut self, less: Self) {
        for (group, lists) in [(Group::Defaults, less.defaults), (Group::Added, less.added)] {
            for (mime, ids) in lists {
                let kept: Vec<String> = ids
                    .into_iter()
                    .filter(|id| !self.is_removed(&mime, id))
                    .collect();
                let list = self.group(group).entry(mime).or_default();
                for id in kept {
                    if !list.contains(&id) {
                        list.push(id);
                    }
                }
            }
        }
        for (mime, ids) in less.removed {
            let list = self.removed.entry(mime).or_default();
            for id in ids {
                if !list.contains(&id) {
                    list.push(id);
                }
            }
        }
    }

    /// The MIME type of the file at `path`: by the everyday table, then
    /// the `mime.types` extensions ([`MimeApps::with_mime_types`]).
    #[must_use]
    pub fn mime_type(&self, path: &Path) -> Option<String> {
        mime_type_for(path).or_else(|| self.extensions.get(&extension(path)?).cloned())
    }

    fn listed<'a>(map: &'a HashMap<String, Vec<String>>, mime: &str) -> &'a [String] {
        map.get(mime).map_or(&[], Vec::as_slice)
    }

    fn is_removed(&self, mime: &str, id: &str) -> bool {
        Self::listed(&self.removed, mime)
            .iter()
            .any(|removed| removed == id)
    }

    fn is_added(&self, mime: &str, id: &str) -> bool {
        Self::listed(&self.added, mime)
            .iter()
            .any(|added| added == id)
    }
}

/// A desktop file id as `mimeapps.list` names it, without `.desktop`.
fn app_id(entry: &str) -> Option<String> {
    let entry = entry.trim();
    let id = entry.strip_suffix(".desktop").unwrap_or(entry);
    (!id.is_empty()).then(|| id.to_owned())
}

/// The apps of `apps` that open the file at `path`, the default first.
/// For its type, then each of its broader types in turn (`type/*`, then
/// `text/plain` for text), so an app for the very type always comes before
/// one for a broader type:
///
/// 1. The defaults `mime_apps` names for it.
/// 2. Apps other than the browser that its added associations name or
///    whose entries declare it, and that aren't removed for it, by name.
/// 3. The browsers that open it, by name.
///
/// Last comes the Seat's browser, so any file opens when nothing else
/// does. Each app is listed once, where it first comes.
#[must_use]
pub fn handlers_for<'a>(
    path: &Path,
    apps: &'a [AppEntry],
    mime_apps: &MimeApps,
) -> Vec<&'a AppEntry> {
    let mut handlers: Vec<&'a AppEntry> = Vec::new();
    let mut push = |app: &'a AppEntry| {
        if !handlers.iter().any(|known| known.id == app.id) {
            handlers.push(app);
        }
    };
    let types: Vec<String> = mime_apps
        .mime_type(path)
        .map(|mime| {
            let broader = broader(&mime);
            std::iter::once(mime).chain(broader).collect()
        })
        .unwrap_or_default();
    let opens = |app: &AppEntry, mime: &str| {
        mime_apps.is_added(mime, &app.id)
            || (app.mime_types.iter().any(|declared| declared == mime)
                && !mime_apps.is_removed(mime, &app.id))
    };
    for mime in &types {
        for id in MimeApps::listed(&mime_apps.defaults, mime) {
            if let Some(app) = apps.iter().find(|app| app.id == *id) {
                push(app);
            }
        }
        let mut found: Vec<&'a AppEntry> = apps.iter().filter(|app| opens(app, mime)).collect();
        found.sort_by_cached_key(|app| (app.is_browser, app.name.to_lowercase(), app.id.clone()));
        for app in found {
            push(app);
        }
    }
    if let Some(browser) = apps.iter().find(|app| app.is_browser) {
        push(browser);
    }
    handlers
}

/// The app whose icon the page of the file at `path` shows: its default
/// app ([`handlers_for`]), unless that is a browser, which opens anything,
/// or the built-in Image Viewer, Text Editor or archive extractor, which
/// the page's own glyph already stands for.
#[must_use]
pub fn document_app_for<'a>(
    path: &Path,
    apps: &'a [AppEntry],
    mime_apps: &MimeApps,
) -> Option<&'a AppEntry> {
    handlers_for(path, apps, mime_apps)
        .first()
        .copied()
        .filter(|app| {
            !app.is_browser
                && ![IMAGE_VIEWER, TEXT_EDITOR, ARCHIVE_EXTRACTOR].contains(&app.id.as_str())
        })
}

/// An app that opens a file, as the built-in apps are told of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHandler {
    /// Its desktop file id, which opening a file with it takes.
    pub id: String,
    /// The name it shows.
    pub name: String,
}

impl From<&AppEntry> for FileHandler {
    fn from(app: &AppEntry) -> Self {
        Self {
            id: app.id.clone(),
            name: app.name.clone(),
        }
    }
}

/// Makes the app `app_id` names the default for files of `mime_type`, in
/// the user's `mimeapps.list` in `home`'s `.config`: its line in
/// `[Default Applications]` replaced or added, the app taken out of the
/// type's `[Removed Associations]` so the choice takes effect, and every
/// other line kept as it was.
///
/// The guest writes as root into the user's home, so nothing is followed:
/// `.config` is opened refusing a link and must be the home's owner's,
/// the list is read only as a small regular file, and the new one is
/// written to a file of its own, given to the home's owner, then renamed
/// over the last.
///
/// # Errors
///
/// When `mime_type` isn't a type of files or `app_id` a desktop file id,
/// when a link or another user's folder is in the way, or when the list
/// can't be read or written.
pub fn set_default_application(home: &Path, mime_type: &str, app_id: &str) -> io::Result<()> {
    if !is_valid(mime_type) || mime_type.ends_with("/*") {
        return Err(invalid("not a type of files"));
    }
    if !is_plain_app_id(app_id) {
        return Err(invalid("not a desktop file id"));
    }
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let home = rustix::fs::open(home, dir_flags, Mode::empty())?;
    let home_stat = fstat(&home)?;
    let owner = (home_stat.st_uid, home_stat.st_gid);
    let root = rustix::process::geteuid().is_root();
    let made = match mkdirat(&home, CONFIG_DIR, CONFIG_MODE) {
        Ok(()) => true,
        Err(Errno::EXIST) => false,
        Err(error) => return Err(error.into()),
    };
    let config = openat(&home, CONFIG_DIR, dir_flags, Mode::empty())?;
    let config_owner = fstat(&config)?.st_uid;
    let expected = if made {
        rustix::process::geteuid().as_raw()
    } else {
        owner.0
    };
    if config_owner != expected {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the configuration folder isn't the home's owner's",
        ));
    }
    let owner = root.then_some(owner);
    if made && let Some((uid, gid)) = owner {
        fchown(&config, Some(uid), Some(gid))?;
    }
    let text = read_list(&config)?;
    write_list(
        &config,
        with_default(&text, mime_type, app_id).as_bytes(),
        owner,
    )
}

/// An error for input that isn't what it should be.
fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, what.to_owned())
}

/// Whether `id` is a plain desktop file id, without `.desktop`: one short
/// name of no path, list or line of its own.
fn is_plain_app_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_APP_ID_LEN
        && !id.starts_with('.')
        && !id.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '/' | ';' | '=' | '[' | ']')
        })
}

/// The text of the `mimeapps.list` in `config`, empty when there is none.
fn read_list(config: &OwnedFd) -> io::Result<String> {
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let fd = match openat(config, MIMEAPPS_LIST, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(String::new()),
        Err(error) => return Err(error.into()),
    };
    let bytes = apps::read_limited(File::from(fd), MAX_LIST_LEN)
        .ok_or_else(|| invalid("mimeapps.list isn't a small regular file"))?;
    String::from_utf8(bytes).map_err(|_| invalid("mimeapps.list isn't text"))
}

/// Replaces the `mimeapps.list` in `config` with `bytes`: written to a new
/// file, given to `owner`, then renamed over it.
fn write_list(config: &OwnedFd, bytes: &[u8], owner: Option<(u32, u32)>) -> io::Result<()> {
    match unlinkat(config, MIMEAPPS_TEMP, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(error) => return Err(error.into()),
    }
    let mut file = File::from(openat(
        config,
        MIMEAPPS_TEMP,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        LIST_MODE,
    )?);
    let written = owner
        .map_or(Ok(()), |(uid, gid)| fchown(&file, Some(uid), Some(gid)))
        .and_then(|()| file.write_all(bytes))
        .and_then(|()| file.sync_all())
        .and_then(|()| {
            renameat(config, MIMEAPPS_TEMP, config, MIMEAPPS_LIST).map_err(io::Error::from)
        });
    if written.is_err() {
        // Best effort: the next write removes it too.
        let _ = unlinkat(config, MIMEAPPS_TEMP, AtFlags::empty());
    }
    written
}

/// `text`, a `mimeapps.list`, with `id` the default for `mime`: the type's
/// first line in `[Default Applications]` replaced, or one added at the
/// group's top or in a new group at the end; any other line for it there
/// dropped; and `id` taken out of its `[Removed Associations]`. Every
/// other line is kept as it was.
fn with_default(text: &str, mime: &str, id: &str) -> String {
    let default = format!("{mime}={id}.desktop;");
    let mut lines: Vec<String> = Vec::new();
    let mut group = None;
    let mut group_top = None;
    let mut written = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(name) = trimmed
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            group = Some(name);
            lines.push(line.to_owned());
            if name == DEFAULTS_GROUP && group_top.is_none() {
                group_top = Some(lines.len());
            }
            continue;
        }
        let value = trimmed
            .split_once('=')
            .filter(|(key, _)| !trimmed.starts_with('#') && key.trim().eq_ignore_ascii_case(mime))
            .map(|(_, value)| value);
        match (group, value) {
            (Some(DEFAULTS_GROUP), Some(_)) => {
                if !written {
                    lines.push(default.clone());
                    written = true;
                }
            }
            (Some(REMOVED_GROUP), Some(value)) => {
                let listed: Vec<&str> = value
                    .split(';')
                    .map(str::trim)
                    .filter(|entry| !entry.is_empty())
                    .collect();
                let kept: Vec<&str> = listed
                    .iter()
                    .copied()
                    .filter(|entry| app_id(entry).as_deref() != Some(id))
                    .collect();
                if kept.len() == listed.len() {
                    lines.push(line.to_owned());
                } else if !kept.is_empty() {
                    lines.push(format!("{mime}={};", kept.join(";")));
                }
            }
            _ => lines.push(line.to_owned()),
        }
    }
    if !written {
        if let Some(top) = group_top {
            lines.insert(top, default);
        } else {
            if lines.last().is_some_and(|line| !line.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push(format!("[{DEFAULTS_GROUP}]"));
            lines.push(default);
        }
    }
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn app(id: &str, name: &str, types: &[&str]) -> AppEntry {
        AppEntry {
            id: id.to_owned(),
            name: name.to_owned(),
            program: id.into(),
            mime_types: types.iter().map(|&mime| mime.to_owned()).collect(),
            ..AppEntry::default()
        }
    }

    fn browser() -> AppEntry {
        AppEntry {
            is_browser: true,
            ..app("chromium", "Chromium", &["text/html", "application/pdf"])
        }
    }

    fn ids<'a>(handlers: &[&'a AppEntry]) -> Vec<&'a str> {
        handlers.iter().map(|app| app.id.as_str()).collect()
    }

    /// A fresh directory, deleted when dropped.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("hotseat-mime-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("mkdir");
            Self(path)
        }

        fn file(&self, name: &str, text: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, text).expect("writes");
            path
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_files_type_comes_from_its_extension_ignoring_case() {
        let mime = |name: &str| mime_type_for(Path::new(name));
        assert_eq!(
            mime("/a/Q4 Summary.PDF").as_deref(),
            Some("application/pdf")
        );
        assert_eq!(mime("notes.md").as_deref(), Some("text/markdown"));
        assert_eq!(
            mime("backup.TAR.GZ").as_deref(),
            Some("application/x-compressed-tar")
        );
        assert_eq!(
            mime("code.tar.zst").as_deref(),
            Some("application/x-zstd-compressed-tar")
        );
        for (name, expected) in [
            (
                "zen.linux-aarch64.tar.xz",
                "application/x-xz-compressed-tar",
            ),
            ("x.TXZ", "application/x-xz-compressed-tar"),
            ("x.Tar.Bz2", "application/x-bzip-compressed-tar"),
            ("x.tbz2", "application/x-bzip-compressed-tar"),
            ("notes.txt.xz", "application/x-xz"),
            ("notes.txt.bz2", "application/x-bzip2"),
        ] {
            assert_eq!(mime(name).as_deref(), Some(expected), "{name}");
        }
        assert_eq!(mime("notes.txt.gz").as_deref(), Some("application/gzip"));
        assert_eq!(mime(".tar.gz").as_deref(), Some("application/gzip"));
        assert_eq!(mime("photo.JPEG").as_deref(), Some("image/jpeg"));
        assert_eq!(mime("main.rs").as_deref(), Some("text/rust"));
        for unknown in ["README", "archive.unknownext", ".bashrc", "dir/"] {
            assert_eq!(mime(unknown), None, "{unknown}");
        }
        for &(extension, mime) in EXTENSIONS {
            assert!(is_valid(mime), "{extension}: {mime}");
            assert_eq!(extension, extension.to_ascii_lowercase());
        }
    }

    #[test]
    fn mime_types_tables_fill_in_unknown_extensions() {
        let dir = Dir::new("types");
        let first = dir.file(
            "first.types",
            "# comment\napplication/x-thing\tthing THG\nbad\nimage/* star\n",
        );
        let second = dir.file("second.types", "application/x-other thing other\n");
        let mime_apps = MimeApps::default().with_mime_types(&[first, second], &Trust::default());
        let mime = |name: &str| mime_apps.mime_type(Path::new(name));
        assert_eq!(mime("a.thg").as_deref(), Some("application/x-thing"));
        assert_eq!(mime("a.thing").as_deref(), Some("application/x-thing"));
        assert_eq!(mime("a.other").as_deref(), Some("application/x-other"));
        assert_eq!(mime("a.star"), None);
        // The everyday table comes first.
        assert_eq!(mime("a.pdf").as_deref(), Some("application/pdf"));
    }

    #[test]
    fn mime_type_values_are_split_trimmed_lowercased_and_checked() {
        assert_eq!(
            parse_mime_types(
                " Text/Plain ;text/markdown;;image/*; text/plain;not a type;/x;x/;*/*;text/x-c++src;"
            ),
            ["text/plain", "text/markdown", "image/*", "text/x-c++src"]
        );
        assert_eq!(parse_mime_types(""), Vec::<String>::new());
    }

    #[test]
    fn mimeapps_lists_read_their_three_groups() {
        let apps = MimeApps::parse(
            "# comment\n[Default Applications]\nText/Markdown=editor.desktop;viewer.desktop;editor.desktop\n\
             [Added Associations]\napplication/pdf=viewer.desktop;\n\
             [Removed Associations]\napplication/pdf=chromium.desktop\n\
             [Other Group]\nimage/png=ignored.desktop\n[Default Applications]\nnot a type=x\n",
        );
        assert_eq!(
            MimeApps::listed(&apps.defaults, "text/markdown"),
            ["editor", "viewer"]
        );
        assert!(apps.is_added("application/pdf", "viewer"));
        assert!(apps.is_removed("application/pdf", "chromium"));
        assert_eq!(
            MimeApps::listed(&apps.defaults, "image/png"),
            [] as [String; 0]
        );
        assert_eq!(apps.defaults.len(), 1);
    }

    #[test]
    fn a_more_important_list_wins_and_its_removals_hide_less_important_ones() {
        let dir = Dir::new("precedence");
        let user = dir.file(
            "user.list",
            "[Default Applications]\ntext/plain=mine.desktop\n\
             [Removed Associations]\ntext/plain=system-editor.desktop\n",
        );
        let etc = dir.file(
            "etc.list",
            "[Default Applications]\ntext/plain=etc-editor.desktop;mine.desktop\n\
             [Added Associations]\ntext/plain=system-editor.desktop;notes.desktop\n\
             [Removed Associations]\ntext/plain=mine.desktop\n",
        );
        let system = dir.file(
            "usr.list",
            "[Default Applications]\ntext/plain=system-editor.desktop;usr-editor.desktop\n",
        );
        let missing = dir.0.join("missing.list");
        let apps = MimeApps::load(&[user, missing, etc, system], &Trust::default());
        assert_eq!(
            MimeApps::listed(&apps.defaults, "text/plain"),
            ["mine", "etc-editor", "usr-editor"],
            "a more important file's removal hides a less important default, not its own"
        );
        assert_eq!(MimeApps::listed(&apps.added, "text/plain"), ["notes"]);
    }

    #[test]
    fn handlers_come_defaults_first_then_by_name_then_the_browser() {
        let apps = [
            browser(),
            app("zed-notes", "Zed Notes", &["text/markdown"]),
            app("editor", "Editor", &["text/markdown", "text/plain"]),
            app("anything", "Anything Text", &["text/*"]),
            app("plain", "Plain", &["text/plain"]),
            app("hidden", "Hidden", &[]),
            app("removed", "Removed", &["text/markdown"]),
            app("viewer", "Viewer", &["application/pdf"]),
        ];
        let mime_apps = MimeApps::parse(
            "[Default Applications]\ntext/markdown=zed-notes.desktop;missing.desktop\n\
             [Added Associations]\ntext/markdown=hidden.desktop\n\
             [Removed Associations]\ntext/markdown=removed.desktop\n",
        );
        let handlers = handlers_for(Path::new("/d/notes.md"), &apps, &mime_apps);
        assert_eq!(
            ids(&handlers),
            [
                "zed-notes",
                "editor",
                "hidden",
                "anything",
                "plain",
                "chromium"
            ]
        );
        assert_eq!(
            document_app_for(Path::new("/d/notes.md"), &apps, &mime_apps).map(|app| &*app.id),
            Some("zed-notes")
        );
        let pdf = handlers_for(Path::new("/d/q4.pdf"), &apps, &MimeApps::default());
        assert_eq!(ids(&pdf), ["viewer", "chromium"]);
        // `text/*` defaults count for any text.
        let wildcard = MimeApps::parse("[Default Applications]\ntext/*=plain.desktop\n");
        let rust = handlers_for(Path::new("main.rs"), &apps, &wildcard);
        assert_eq!(ids(&rust), ["plain", "anything", "editor", "chromium"]);
    }

    /// The apps whose desktop entries the image writes itself.
    #[cfg(unix)]
    fn image_apps() -> Vec<AppEntry> {
        const BUILD: &str = include_str!("../../../image/rootfs/build.sh");
        BUILD
            .split("cat <<'EOF' >\"$root/usr/local/share/applications/")
            .skip(1)
            .filter_map(|chunk| {
                let (id, rest) = chunk.split_once(".desktop\"\n")?;
                let text = rest.split("\nEOF\n").next()?;
                apps::parse_untrusted_entry(id, text, &[], std::ffi::OsStr::new("chromium"), None)
            })
            .collect()
    }

    #[test]
    #[cfg(unix)]
    fn the_images_own_apps_open_pictures_and_text_and_leave_pages_to_the_browser() {
        let mut apps = image_apps();
        let viewer = apps
            .iter()
            .find(|app| app.id == IMAGE_VIEWER)
            .expect("the Image Viewer");
        assert_eq!(
            viewer.mime_types,
            crate::ui::image_view::MIME_TYPES,
            "what it decodes"
        );
        assert!(apps.iter().any(|app| app.id == TEXT_EDITOR));
        assert!(
            apps.iter()
                .any(|app| app.id == "hotseat-monitor" && app.name == "Activity Monitor")
        );
        // As Debian's browser declares itself.
        apps.push(AppEntry {
            is_browser: true,
            ..app(
                "chromium",
                "Chromium",
                &[
                    "text/html",
                    "text/xml",
                    "application/xml",
                    "application/pdf",
                    "image/png",
                    "image/jpeg",
                    "image/webp",
                    "image/gif",
                ],
            )
        });
        let first = |name: &str| {
            handlers_for(Path::new(name), &apps, &MimeApps::default())
                .first()
                .map(|app| app.id.clone())
        };
        for picture in [
            "a.png", "a.JPG", "a.webp", "a.gif", "a.bmp", "a.ico", "a.tga", "a.ppm", "a.qoi",
            "a.svg",
        ] {
            assert_eq!(first(picture).as_deref(), Some(IMAGE_VIEWER), "{picture}");
        }
        for text in [
            "notes.txt",
            "main.rs",
            "README.md",
            "data.json",
            "Cargo.toml",
            "run.sh",
        ] {
            assert_eq!(first(text).as_deref(), Some(TEXT_EDITOR), "{text}");
        }
        for page in ["index.html", "q4.pdf"] {
            assert_eq!(first(page).as_deref(), Some("chromium"), "{page}");
        }
        // The Package Installer, out of the menu, opens what its entry
        // declares.
        assert_eq!(
            mime_type_for(Path::new("ripgrep_14.1.1-1_arm64.deb")).as_deref(),
            Some("application/vnd.debian.binary-package")
        );
    }

    #[test]
    fn the_browser_opens_what_nothing_else_does_and_badges_nothing() {
        let apps = [browser(), app("viewer", "Viewer", &["application/pdf"])];
        for name in ["page.html", "archive.unknownext", "README", "photo.png"] {
            let path = Path::new(name);
            assert_eq!(
                ids(&handlers_for(path, &apps, &MimeApps::default())),
                ["chromium"],
                "{name}"
            );
            assert_eq!(document_app_for(path, &apps, &MimeApps::default()), None);
        }
        // A browser chosen as the default leads, and still badges nothing.
        let chosen = MimeApps::parse("[Default Applications]\napplication/pdf=chromium.desktop\n");
        let pdf = Path::new("q4.pdf");
        assert_eq!(
            ids(&handlers_for(pdf, &apps, &chosen)),
            ["chromium", "viewer"]
        );
        assert_eq!(document_app_for(pdf, &apps, &chosen), None);
        assert_eq!(
            document_app_for(pdf, &apps, &MimeApps::default()).map(|app| &*app.id),
            Some("viewer")
        );
        assert_eq!(
            ids(&handlers_for(pdf, &[], &MimeApps::default())),
            [] as [&str; 0]
        );
    }

    #[test]
    fn an_app_for_the_very_type_comes_before_one_for_a_broader_type() {
        let plain_default = MimeApps::parse("[Default Applications]\ntext/plain=editor.desktop\n");
        let editor = app("editor", "Editor", &["text/plain"]);
        // A plain-text default never takes a web page from the browser.
        let apps = [browser(), editor.clone()];
        let page = Path::new("page.html");
        assert_eq!(
            ids(&handlers_for(page, &apps, &plain_default)),
            ["chromium", "editor"]
        );
        assert_eq!(
            ids(&handlers_for(page, &apps, &MimeApps::default())),
            ["chromium", "editor"]
        );
        // Nor an SVG from the app that declares SVG.
        let apps = [
            browser(),
            editor.clone(),
            app("svg", "Vector Viewer", &["image/svg+xml"]),
        ];
        assert_eq!(
            ids(&handlers_for(Path::new("icon.svg"), &apps, &plain_default)),
            ["svg", "editor", "chromium"]
        );
        // For the same type, a dedicated app still comes before the browser.
        let apps = [
            browser(),
            app("papers", "Document Viewer", &["application/pdf"]),
        ];
        assert_eq!(
            ids(&handlers_for(
                Path::new("doc.pdf"),
                &apps,
                &MimeApps::default()
            )),
            ["papers", "chromium"]
        );
        let apps = [
            AppEntry {
                is_browser: true,
                ..app("chromium", "Chromium", &["text/markdown"])
            },
            app("notes", "Notes", &["text/markdown"]),
            editor,
        ];
        assert_eq!(
            ids(&handlers_for(Path::new("a.md"), &apps, &plain_default)),
            ["notes", "chromium", "editor"]
        );
    }

    /// The user's list in `home`, as written.
    fn user_list(home: &Path) -> String {
        fs::read_to_string(home.join(".config/mimeapps.list")).expect("written")
    }

    #[test]
    fn a_chosen_default_is_written_to_a_new_list_and_wins() {
        let home = Dir::new("default-fresh");
        set_default_application(&home.0, "text/markdown", "editor").expect("written");
        assert_eq!(
            user_list(&home.0),
            "[Default Applications]\ntext/markdown=editor.desktop;\n"
        );
        // It reads back as the file's default, over every other app.
        let apps = [
            browser(),
            app("viewer", "A Viewer", &["text/markdown"]),
            app("editor", "Editor", &["text/plain"]),
        ];
        let notes = Path::new("/d/notes.md");
        let before = handlers_for(notes, &apps, &MimeApps::default());
        assert_eq!(ids(&before), ["viewer", "editor", "chromium"]);
        let loaded = MimeApps::load(&[home.0.join(".config/mimeapps.list")], &Trust::default());
        assert_eq!(
            ids(&handlers_for(notes, &apps, &loaded)),
            ["editor", "viewer", "chromium"]
        );
        // Choosing again replaces it.
        set_default_application(&home.0, "text/markdown", "viewer").expect("written");
        let loaded = MimeApps::load(&[home.0.join(".config/mimeapps.list")], &Trust::default());
        assert_eq!(
            document_app_for(notes, &apps, &loaded).map(|app| &*app.id),
            Some("viewer")
        );
    }

    #[test]
    fn a_chosen_default_keeps_every_other_line_and_clears_its_removal() {
        let home = Dir::new("default-kept");
        fs::create_dir(home.0.join(".config")).expect("mkdir");
        let list = "# Mine\n[Added Associations]\ntext/markdown=viewer.desktop;\n\n\
                    [Default Applications]\nimage/png=gimp.desktop;\nText/Markdown=old.desktop;other.desktop;\n\
                    text/markdown=again.desktop\n\n\
                    [Removed Associations]\ntext/markdown=editor.desktop;viewer.desktop;\n\
                    application/pdf=editor.desktop;\ntext/plain=editor\n";
        fs::write(home.0.join(".config/mimeapps.list"), list).expect("writes");
        set_default_application(&home.0, "text/markdown", "editor").expect("written");
        assert_eq!(
            user_list(&home.0),
            "# Mine\n[Added Associations]\ntext/markdown=viewer.desktop;\n\n\
             [Default Applications]\nimage/png=gimp.desktop;\ntext/markdown=editor.desktop;\n\n\
             [Removed Associations]\ntext/markdown=viewer.desktop;\n\
             application/pdf=editor.desktop;\ntext/plain=editor\n"
        );
        // A type not listed yet goes at its group's top, and a removal
        // naming the app alone goes with it.
        set_default_application(&home.0, "text/plain", "editor").expect("written");
        assert_eq!(
            user_list(&home.0),
            "# Mine\n[Added Associations]\ntext/markdown=viewer.desktop;\n\n\
             [Default Applications]\ntext/plain=editor.desktop;\nimage/png=gimp.desktop;\n\
             text/markdown=editor.desktop;\n\n\
             [Removed Associations]\ntext/markdown=viewer.desktop;\n\
             application/pdf=editor.desktop;\n"
        );
        // A list without the group gains one at its end.
        fs::write(
            home.0.join(".config/mimeapps.list"),
            "[Added Associations]\nx/y=a;",
        )
        .expect("writes");
        set_default_application(&home.0, "application/pdf", "viewer").expect("written");
        assert_eq!(
            user_list(&home.0),
            "[Added Associations]\nx/y=a;\n\n[Default Applications]\napplication/pdf=viewer.desktop;\n"
        );
        assert!(
            !home.0.join(".config/.mimeapps.list.tmp").exists(),
            "nothing is left behind"
        );
    }

    #[test]
    fn a_chosen_default_refuses_odd_input_and_never_follows_a_link() {
        use std::os::unix::fs::symlink;

        let home = Dir::new("default-refused");
        for (mime, id) in [
            ("text/markdown", ""),
            ("text/markdown", "a/b"),
            ("text/markdown", "a b"),
            ("text/markdown", "a;b"),
            ("text/markdown", "a\nb"),
            ("text/markdown", "a\0b"),
            ("text/markdown", "a=b"),
            ("text/markdown", "[a]"),
            ("text/markdown", ".."),
            ("text/*", "editor"),
            ("text", "editor"),
            ("Text/Markdown", "editor"),
            ("text/mark down", "editor"),
            ("text/markdown=x", "editor"),
            ("text/markdown\n[x]", "editor"),
        ] {
            let error = set_default_application(&home.0, mime, id).expect_err("refused");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{mime:?} {id:?}");
        }
        assert!(!home.0.join(".config").exists(), "nothing was made");

        // A linked list is neither read nor written through.
        let outside = Dir::new("default-outside");
        let target = outside.file("mimeapps.list", "[Default Applications]\n");
        fs::create_dir(home.0.join(".config")).expect("mkdir");
        symlink(&target, home.0.join(".config/mimeapps.list")).expect("link");
        set_default_application(&home.0, "text/markdown", "editor").expect_err("a link");
        assert_eq!(
            fs::read_to_string(&target).expect("reads"),
            "[Default Applications]\n"
        );
        // Nor is a linked configuration folder.
        fs::remove_dir_all(home.0.join(".config")).expect("rm");
        symlink(&outside.0, home.0.join(".config")).expect("link");
        set_default_application(&home.0, "text/markdown", "editor").expect_err("a link");
        assert_eq!(
            fs::read_to_string(&target).expect("reads"),
            "[Default Applications]\n"
        );
        assert!(!outside.0.join(".mimeapps.list.tmp").exists());
    }

    #[test]
    fn mimeapps_lists_are_ordered_as_the_specification_says() {
        let home = Path::new("/home/seat");
        let dirs = [
            PathBuf::from("/a/applications"),
            PathBuf::from("/b/applications"),
        ];
        let paths = mimeapps_paths(home, &dirs);
        assert_eq!(paths.first(), Some(&home.join(".config/mimeapps.list")));
        assert!(paths.contains(&PathBuf::from("/etc/xdg/mimeapps.list")));
        assert_eq!(
            paths[paths.len() - 2..],
            [
                PathBuf::from("/a/applications/mimeapps.list"),
                PathBuf::from("/b/applications/mimeapps.list")
            ]
        );
        let defaults = default_mimeapps_paths(home);
        let xdg = defaults
            .iter()
            .position(|path| path == Path::new("/etc/xdg/mimeapps.list"));
        let share = defaults
            .iter()
            .position(|path| path == Path::new("/usr/share/applications/mimeapps.list"));
        assert!(
            xdg.is_some() && share.is_some() && xdg < share,
            "{defaults:?}"
        );
        assert!(default_mime_types_paths().contains(&Path::new("/etc/mime.types").to_path_buf()));
    }
}
