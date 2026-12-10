//! The apps the Start menu offers: the Seat image's desktop entries, read
//! as the [Desktop Entry Specification] has them.
//!
//! An entry's `Exec` becomes a program and its arguments, unquoted as the
//! specification says, and is never handed to a shell. The browser the
//! Seat is configured with is marked, so the menu starts it with the
//! Seat's own flags; when no entry names it, one is made up for it, so the
//! menu always offers it.
//!
//! An entry's `Icon` is looked up as a PNG in the `hicolor` theme and
//! `pixmaps`, as the [Icon Theme Specification] orders them, and kept
//! small; an app without one gets a drawn tile instead.
//!
//! [Icon Theme Specification]: https://specifications.freedesktop.org/icon-theme-spec/latest/
//! [Desktop Entry Specification]: https://specifications.freedesktop.org/desktop-entry-spec/latest/

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use rustix::fs::{Mode, OFlags, fstat, openat};
use tiny_skia::Pixmap;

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
/// the PNG's header is checked before it is decoded, so a small file
/// never inflates into a huge image.
const MAX_ICON_BYTES: u64 = 512 * 1024;
const MAX_ICON_SIDE: u32 = 512;
/// The `hicolor` sizes looked in, the one nearest the icons' drawn sizes
/// first.
const ICON_SIZES: &[&str] = &["64x64", "48x48", "128x128", "256x256", "32x32"];
/// What every PNG file starts with, and its first chunk's type.
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const PNG_HEADER: &[u8] = b"IHDR";

/// One app the Start menu offers.
#[derive(Debug, Clone, PartialEq)]
pub struct AppEntry {
    /// The desktop file's name without `.desktop`, unique among the apps.
    pub id: String,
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
}

/// Where desktop entries are, most important first: the user's own, then
/// the system's, as the XDG Base Directory specification orders them.
#[must_use]
pub fn default_dirs(home: &Path) -> Vec<PathBuf> {
    vec![
        home.join(".local/share/applications"),
        PathBuf::from("/usr/local/share/applications"),
        PathBuf::from("/usr/share/applications"),
    ]
}

/// Where apps' PNG icons are, most important first: the `hicolor` theme's
/// app icons by size, then `pixmaps`, in the user's own data directory,
/// then the system's.
#[must_use]
pub fn default_icon_dirs(home: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for share in [
        home.join(".local/share"),
        PathBuf::from("/usr/local/share"),
        PathBuf::from("/usr/share"),
    ] {
        for size in ICON_SIZES {
            dirs.push(share.join("icons/hicolor").join(size).join("apps"));
        }
        // `/usr/local/share/pixmaps` is no standard place.
        if share != Path::new("/usr/local/share") {
            dirs.push(share.join("pixmaps"));
        }
    }
    dirs
}

/// The apps in `dirs`, most important first: an entry in an earlier
/// directory hides one by the same name in a later one. The browser comes
/// first, the rest by name. Their icons are looked up in `icon_dirs`
/// ([`default_icon_dirs`]). `browser` is the program the Seat starts as
/// its browser; when no entry names it, it gets one of its own.
#[must_use]
pub fn discover_apps(dirs: &[PathBuf], icon_dirs: &[PathBuf], browser: &OsStr) -> Vec<AppEntry> {
    let mut seen = HashSet::new();
    let mut apps = Vec::new();
    let mut scanned = 0;
    for dir in dirs {
        let mut found = Vec::new();
        collect_entries(dir, dir, 0, &mut scanned, &mut found);
        found.sort();
        for (id, path) in found {
            if apps.len() == MAX_APPS {
                break;
            }
            // Hidden or not, the first entry by a desktop file id decides it.
            if !seen.insert(id.clone()) {
                continue;
            }
            let Some(text) = read_entry(&path) else {
                continue;
            };
            if let Some(app) = parse_entry(&id, &text, icon_dirs, browser) {
                apps.push(app);
            }
        }
        if scanned == MAX_SCANNED {
            tracing::warn!(dir = %dir.display(), "too many desktop entries; the rest are left out");
            break;
        }
    }
    if !apps.iter().any(|app| app.is_browser) && !browser.is_empty() {
        apps.push(browser_entry(browser, icon_dirs));
    }
    apps.sort_by_cached_key(|app| (!app.is_browser, app.name.to_lowercase()));
    apps
}

/// Walks `dir` under `root` up to [`MAX_DEPTH`] and [`MAX_SCANNED`],
/// collecting `(desktop_id, path)` pairs. Directory symlinks are never
/// traversed so cycles cannot loop.
fn collect_entries(
    root: &Path,
    dir: &Path,
    depth: usize,
    scanned: &mut usize,
    found: &mut Vec<(String, PathBuf)>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut subdirs = Vec::new();
    for entry in entries {
        if *scanned >= MAX_SCANNED {
            return;
        }
        *scanned += 1;
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        // `file_type()` uses `lstat`, so directory symlinks are not entered.
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            if depth < MAX_DEPTH {
                subdirs.push(path);
            }
            continue;
        }
        if path.extension() == Some(OsStr::new("desktop"))
            && let Some(id) = desktop_id(root, &path)
        {
            found.push((id, path));
        }
    }
    subdirs.sort();
    for subdir in subdirs {
        if *scanned >= MAX_SCANNED {
            return;
        }
        collect_entries(root, &subdir, depth + 1, scanned, found);
    }
}

/// The `FreeDesktop` file id for `path` under `root`: the relative path with
/// `.desktop` stripped and `/` replaced by `-` (e.g., `vendor/editor.desktop`
/// becomes `vendor-editor`).
fn desktop_id(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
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

/// The text of the desktop entry at `path`, when it is a small UTF-8
/// regular file.
fn read_entry(path: &Path) -> Option<String> {
    String::from_utf8(read_small(path, MAX_ENTRY_LEN)?).ok()
}

/// The text of the desktop entry open as `file`, when it is a small UTF-8
/// regular file.
pub(crate) fn read_entry_file(file: File) -> Option<String> {
    String::from_utf8(read_limited(file, MAX_ENTRY_LEN)?).ok()
}

/// The bytes of the regular file at `path`, when it holds at most `max`.
/// It is opened without blocking and checked before it is read, so a FIFO
/// or device in its place never holds up the Seat's boot.
fn read_small(path: &Path, max: u64) -> Option<Vec<u8>> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    read_limited(File::from(fd), max)
}

/// The bytes of `file`, when it is a regular file holding at most `max`.
fn read_limited(file: File, max: u64) -> Option<Vec<u8>> {
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes).ok()?;
    u64::try_from(bytes.len())
        .is_ok_and(|len| len <= max)
        .then_some(bytes)
}

/// The icon an entry's `Icon` value names: an absolute path to a PNG file,
/// or an icon's name, with or without `.png`, looked up in `icon_dirs`. A
/// name with a `/` in it is no name.
fn find_icon(icon: &str, icon_dirs: &[PathBuf]) -> Option<Arc<Pixmap>> {
    let path = Path::new(icon);
    if path.is_absolute() {
        let plain = path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)));
        return (plain && path.extension() == Some(OsStr::new("png")))
            .then(|| load_icon(path))
            .flatten();
    }
    let name = icon.strip_suffix(".png").unwrap_or(icon);
    if name.is_empty() || name.starts_with('.') || name.contains('/') {
        return None;
    }
    let file = format!("{name}.png");
    icon_dirs.iter().find_map(|dir| load_icon(&dir.join(&file)))
}

/// The PNG icon at `path`, made small: a small regular file whose header
/// names an image at most [`MAX_ICON_SIDE`] on a side, decoded.
fn load_icon(path: &Path) -> Option<Arc<Pixmap>> {
    let bytes = read_small(path, MAX_ICON_BYTES)?;
    decode_icon(&bytes)
}

/// Decodes a small PNG icon and shrinks it to [`crate::ui::icons::STORED_ICON`].
fn decode_icon(bytes: &[u8]) -> Option<Arc<Pixmap>> {
    let (width, height) = png_size(bytes)?;
    if width > MAX_ICON_SIDE || height > MAX_ICON_SIDE {
        return None;
    }
    let image = Pixmap::decode_png(bytes).ok()?;
    crate::ui::icons::shrink(image).map(Arc::new)
}

/// Looks up a plain icon name (never an absolute path) for an untrusted
/// user-owned desktop entry without following symlinks on the icon file or
/// bypassing `owner_uid`'s read/traverse permissions when running as root.
fn find_untrusted_icon(
    icon: &str,
    icon_dirs: &[PathBuf],
    owner_uid: Option<u32>,
) -> Option<Arc<Pixmap>> {
    let path = Path::new(icon);
    if path.is_absolute() {
        return None;
    }
    let name = icon.strip_suffix(".png").unwrap_or(icon);
    if name.is_empty() || name.starts_with('.') || name.contains('/') {
        return None;
    }
    let file = format!("{name}.png");
    icon_dirs
        .iter()
        .find_map(|dir| load_untrusted_icon(dir, &file, owner_uid))
}

/// Opens `file` inside `dir` with `O_NOFOLLOW`, rejecting symlinked
/// directories/files and any path `owner_uid` cannot traverse and read.
fn load_untrusted_icon(dir: &Path, file: &str, owner_uid: Option<u32>) -> Option<Arc<Pixmap>> {
    let dir_fd = match owner_uid {
        Some(uid) => open_untrusted_dir(dir, uid)?,
        None => rustix::fs::open(
            dir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?,
    };
    let fd = openat(
        &dir_fd,
        file,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    if let Some(uid) = owner_uid {
        let stat = fstat(&fd).ok()?;
        let readable = stat.st_uid == uid || (stat.st_mode & 0o004 != 0);
        if !readable {
            return None;
        }
    }
    let bytes = read_limited(File::from(fd), MAX_ICON_BYTES)?;
    decode_icon(&bytes)
}

/// Opens `dir` step by step from `/` with `O_NOFOLLOW` on every component,
/// verifying `uid` can traverse each ancestor and read/traverse `dir`.
fn open_untrusted_dir(dir: &Path, uid: u32) -> Option<OwnedFd> {
    let mut components = dir.components();
    if !matches!(components.next(), Some(Component::RootDir)) {
        return None;
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut current = rustix::fs::open("/", flags, Mode::empty()).ok()?;
    for component in components {
        let Component::Normal(segment) = component else {
            return None;
        };
        let stat = fstat(&current).ok()?;
        if stat.st_uid != uid && (stat.st_mode & 0o001 == 0) {
            return None;
        }
        current = openat(&current, segment, flags, Mode::empty()).ok()?;
    }
    let stat = fstat(&current).ok()?;
    if stat.st_uid != uid && (stat.st_mode & 0o005 != 0o005) {
        return None;
    }
    Some(current)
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
fn browser_entry(browser: &OsStr, icon_dirs: &[PathBuf]) -> AppEntry {
    let name = file_name(browser);
    let chromium = name.is_some_and(|name| CHROMIUM_NAMES.contains(&name));
    AppEntry {
        id: BROWSER_ID.to_owned(),
        name: if chromium { "Chromium" } else { "Web Browser" }.to_owned(),
        comment: Some("Browse the web".to_owned()),
        program: browser.to_owned(),
        args: Vec::new(),
        is_browser: true,
        icon: name.and_then(|name| find_icon(name, icon_dirs)),
        icon_name: name.map(str::to_owned),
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

/// The app the desktop entry `text`, named `id`, describes, if the menu
/// shows it.
pub(crate) fn parse_entry(
    id: &str,
    text: &str,
    icon_dirs: &[PathBuf],
    browser: &OsStr,
) -> Option<AppEntry> {
    parse_entry_inner(id, text, icon_dirs, browser, true, None)
}

/// Like [`parse_entry`], for an untrusted user-owned desktop shortcut read
/// by the root compositor: ignores `TryExec` (avoiding root-privileged path
/// probes) and refuses absolute or symlinked `Icon` files outside
/// `owner_uid`'s permissions.
pub(crate) fn parse_untrusted_entry(
    id: &str,
    text: &str,
    icon_dirs: &[PathBuf],
    browser: &OsStr,
    owner_uid: Option<u32>,
) -> Option<AppEntry> {
    parse_entry_inner(id, text, icon_dirs, browser, false, owner_uid)
}

fn parse_entry_inner(
    id: &str,
    text: &str,
    icon_dirs: &[PathBuf],
    browser: &OsStr,
    trusted: bool,
    owner_uid: Option<u32>,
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
    if get("Type") != Some("Application") || flag("NoDisplay") || flag("Hidden") {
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
    let mut command = split_exec(&unescape(get("Exec")?), &name)?.into_iter();
    let program = OsString::from(command.next()?);
    let comment = get("Comment").map(unescape).filter(|text| !text.is_empty());
    let icon_name = get("Icon").map(unescape).filter(|icon| !icon.is_empty());
    let icon = icon_name.as_deref().and_then(|icon| {
        if trusted {
            find_icon(icon, icon_dirs)
        } else {
            find_untrusted_icon(icon, icon_dirs, owner_uid)
        }
    });
    Some(AppEntry {
        id: id.to_owned(),
        is_browser: is_browser(&program, browser),
        name,
        comment,
        program,
        args: command.map(OsString::from).collect(),
        icon,
        icon_name,
    })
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
    let mut args = Vec::new();
    let mut arg = String::new();
    // Whether `arg` started, even if empty, as `""` does.
    let mut started = false;
    // Whether a field code was dropped from `arg`.
    let mut dropped = false;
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
                            escaped @ ('"' | '`' | '$' | '\\') => arg.push(escaped),
                            other => {
                                arg.push('\\');
                                arg.push(other);
                            }
                        },
                        other => arg.push(other),
                    }
                }
            }
            '%' => {
                started = true;
                match chars.next() {
                    Some('%') => arg.push('%'),
                    Some('c') => arg.push_str(name),
                    // A field code, or a lone `%` at the end: dropped.
                    _ => dropped = true,
                }
            }
            other => {
                started = true;
                arg.push(other);
            }
        }
    }
    if started && !(dropped && arg.is_empty()) {
        args.push(arg);
    }
    (!args.first()?.is_empty()).then_some(args)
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

        let apps = discover_apps(std::slice::from_ref(&dir.0), &[], OsStr::new(CHROMIUM));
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
                name: "Text Editor".to_owned(),
                comment: Some("Edit text files".to_owned()),
                program: "gnome-text-editor".into(),
                args: Vec::new(),
                is_browser: false,
                icon: None,
                icon_name: None,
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

        let apps = discover_apps(std::slice::from_ref(&dir.0), &[], OsStr::new(""));
        let names: Vec<&str> = apps.iter().map(|app| app.name.as_str()).collect();
        assert_eq!(names, ["Visible"]);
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
            let apps = discover_apps(dirs, &[], OsStr::new("/usr/bin/chromium"));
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
                }]
            );
        }
        assert_eq!(
            discover_apps(&[], &[], OsStr::new("firefox"))[0].name,
            "Web Browser"
        );
        assert_eq!(discover_apps(&[], &[], OsStr::new("")), []);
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
            let _ = sender.send(discover_apps(&dirs, &[], OsStr::new("")));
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
        let apps = discover_apps(std::slice::from_ref(&dir.0), &[], OsStr::new(""));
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

        let apps = discover_apps(&[user.0.clone(), system.0.clone()], &[], OsStr::new(""));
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
        fs::write(pixmaps.join("gimp.png"), png(256, 128)).expect("writes");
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
        let apps = discover_apps(&[apps_dir], &icon_dirs, OsStr::new(""));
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
                ("gimp", Some((64, 32))),
                ("missing", None),
                ("own", Some((16, 16))),
            ]
        );
        // The browser's made-up entry takes the icon named after it.
        let browser = discover_apps(&[], &icon_dirs, OsStr::new("/usr/bin/chromium"));
        assert!(browser[0].icon.is_some());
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
            assert!(find_icon(icon, &icon_dirs).is_none(), "{icon}");
        }
        assert!(find_icon(&secret.display().to_string(), &icon_dirs).is_some());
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
            .map(|name| (name, find_icon(name, &icon_dirs).is_some()))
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
        // are all refused with owner_uid = Some(..).
        for (id, icon) in [("sym-file", "link"), ("sym-ancestor", "smuggled")] {
            let text = format!(
                "[Desktop Entry]\nType=Application\nName={id}\nExec=/usr/bin/true\nIcon={icon}\n"
            );
            let parsed = parse_untrusted_entry(id, &text, &icon_dirs, browser, Some(my_uid))
                .expect("parses");
            assert!(parsed.icon.is_none(), "{id} must be refused");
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
    }
}
