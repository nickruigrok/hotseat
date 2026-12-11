//! Files' Favorites: the shortcuts in the sidebar between Home and the
//! Trash, kept where GTK keeps its bookmarks, `~/.config/gtk-3.0/bookmarks`:
//! a `file://` URI a line, its label after a space. The Applications view
//! is pinned as `applications:///`. Only a folder in the home or the files
//! folder is ever taken, so a bookmark can't lead Files elsewhere; a
//! shortcut removed is only a line removed, never its folder.
//!
//! The file is reached from the home through no link, read only when it
//! is a regular file, and replaced whole through a file of Files' own made
//! beside it, so nothing a link or a FIFO stands in for is ever read or
//! written.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use rustix::fs::{AtFlags, CWD, Mode, OFlags, mkdirat, openat, renameat, unlinkat};
use rustix::io::Errno;

use super::{home_folder, home_folder_glyph};
use crate::file_uri;
use crate::files::open_dir;
use crate::ui::icons::Glyph;

/// The folders GTK keeps its bookmarks in, from the home, and their file.
const CONFIG: [&str; 2] = [".config", "gtk-3.0"];
const BOOKMARKS: &str = "bookmarks";
/// The Applications view's pin.
const APPLICATIONS_URI: &str = "applications:///";
/// The largest bookmarks file read.
const MAX_BYTES: u64 = 64 * 1024;
/// The most Favorites kept: taken from the file, and pinned.
pub(super) const MAX_FAVORITES: usize = 64;
/// How many names a temporary file is tried under before saving gives
/// up, each taken by another's.
const MAX_TEMPORARY: u32 = 16;
/// What numbers this process's temporary files.
static TEMPORARY: AtomicU32 = AtomicU32::new(0);

/// A shortcut in the sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Favorite {
    /// A folder, shown as its label or else its name.
    Folder {
        path: PathBuf,
        label: Option<String>,
    },
    /// The apps installed, listed in Files.
    Applications,
}

/// The folders Files keeps Favorites of: the home and the files folder,
/// and the home's own folders by name ([`super::home_folders`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Roots {
    pub(super) home: PathBuf,
    pub(super) files: PathBuf,
    pub(super) folders: Vec<OsString>,
}

impl Favorite {
    /// Whether it is `other` with another label, or the same: one folder
    /// is a Favorite once.
    pub(super) fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Folder { path, .. }, Self::Folder { path: other, .. }) => path == other,
            (Self::Applications, Self::Applications) => true,
            _ => false,
        }
    }
}

impl Roots {
    /// Whether `path` is one of the roots or in one, by plain names only:
    /// no `.`, `..` or relative part can take it out.
    pub(super) fn hold(&self, path: &Path) -> bool {
        // `components` skips a `.` inside a path, so its bytes are read.
        let plain = path
            .as_os_str()
            .as_bytes()
            .split(|&byte| byte == b'/')
            .all(|segment| !matches!(segment, b"." | b".."));
        plain
            && [&self.home, &self.files].into_iter().any(|root| {
                path.strip_prefix(root).is_ok_and(|rest| {
                    rest.components()
                        .all(|part| matches!(part, Component::Normal(_)))
                })
            })
    }

    /// The Favorites before any are changed: the Applications view, then
    /// the home's own folders.
    pub(super) fn defaults(&self) -> Vec<Favorite> {
        std::iter::once(Favorite::Applications)
            .chain(self.folders.iter().map(|folder| Favorite::Folder {
                path: self.home.join(folder),
                label: None,
            }))
            .collect()
    }

    /// Which of the home's own folders `path` is.
    pub(super) fn home_folder(&self, path: &Path) -> Option<&OsStr> {
        home_folder(&self.home, &self.folders, path)
    }

    /// What `favorite` is called in the sidebar: its label, or a known
    /// folder's name, or its own.
    pub(super) fn label(favorite: &Favorite) -> String {
        match favorite {
            Favorite::Applications => "Applications".to_owned(),
            Favorite::Folder {
                label: Some(label), ..
            } => label.clone(),
            Favorite::Folder { path, label: None } => super::label(path),
        }
    }

    /// The glyph `favorite` is drawn with.
    pub(super) fn glyph(&self, favorite: &Favorite) -> Glyph {
        let Favorite::Folder { path, .. } = favorite else {
            return Glyph::Apps;
        };
        self.home_folder(path)
            .map_or(Glyph::Folder, home_folder_glyph)
    }

    /// The Favorites saved in the home, or [`Roots::defaults`] while none
    /// are. A line that isn't a folder in the roots, or repeats one, is
    /// skipped.
    pub(super) fn load(&self) -> Vec<Favorite> {
        let read = config_dir(&self.home, false)
            .ok()
            .and_then(|dir| read_bookmarks(&dir));
        match read {
            Some(bytes) => self.parse(&bytes),
            None => self.defaults(),
        }
    }

    /// The Favorites in a bookmarks file's `bytes`.
    pub(super) fn parse(&self, bytes: &[u8]) -> Vec<Favorite> {
        self.split_entries(bytes).0
    }

    /// Splits a bookmarks file into the Favorites Files manages and any
    /// unsupported/overflow lines (e.g. remote URLs or out-of-root paths)
    /// preserved verbatim on save so editing Favorites never erases other
    /// apps' bookmarks.
    fn split_entries(&self, bytes: &[u8]) -> (Vec<Favorite>, Vec<Vec<u8>>) {
        let mut favorites = Vec::new();
        let mut preserved = Vec::new();
        for line in bytes.split(|&byte| byte == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() {
                continue;
            }
            let (uri, label) = match line.iter().position(|&byte| byte == b' ') {
                Some(space) => (&line[..space], Some(&line[space + 1..])),
                None => (line, None),
            };
            let favorite = if uri == APPLICATIONS_URI.as_bytes() {
                Favorite::Applications
            } else {
                let Some(path) = file_uri::path(uri).filter(|path| self.hold(path)) else {
                    preserved.push(line.to_vec());
                    continue;
                };
                Favorite::Folder {
                    path,
                    label: label.and_then(shown_label),
                }
            };
            if favorites.iter().any(|kept: &Favorite| kept.same(&favorite)) {
                continue;
            }
            if favorites.len() == MAX_FAVORITES {
                preserved.push(line.to_vec());
            } else {
                favorites.push(favorite);
            }
        }
        (favorites, preserved)
    }

    /// Saves `favorites` in the home, the file replaced whole so a reader
    /// never sees half of it: written to a new file of its own beside it,
    /// the person's alone, then renamed over it, keeping any unmanaged lines
    /// other apps put in the shared file. The folders on the way are made
    /// where missing and never followed when links.
    ///
    /// # Errors
    ///
    /// When the file can't be written.
    pub(super) fn save(&self, favorites: &[Favorite]) -> io::Result<()> {
        let dir = config_dir(&self.home, true)?;
        let preserved = read_bookmarks(&dir)
            .map(|bytes| self.split_entries(&bytes).1)
            .unwrap_or_default();
        let mut content = serialize(favorites).into_bytes();
        for line in preserved {
            content.extend_from_slice(&line);
            content.push(b'\n');
        }
        let (temporary, file) = temporary(&dir)?;
        let written = File::from(file)
            .write_all(&content)
            .and_then(|()| Ok(renameat(&dir, &temporary, &dir, BOOKMARKS)?));
        if written.is_err() {
            // Ours, made above: nothing else can be under its name.
            let _ = unlinkat(&dir, &temporary, AtFlags::empty());
        }
        written
    }
}

/// Reads the bookmarks file in `dir` without following links or blocking on a FIFO.
fn read_bookmarks(dir: &OwnedFd) -> Option<Vec<u8>> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY;
    let file = openat(dir, BOOKMARKS, flags | OFlags::CLOEXEC, Mode::empty()).ok()?;
    crate::apps::read_limited(File::from(file), MAX_BYTES)
}

/// The folder the bookmarks are kept in, open: reached from `home` one
/// folder at a time, each refusing a link, and when `make`, made where
/// missing, the person's alone.
fn config_dir(home: &Path, make: bool) -> io::Result<OwnedFd> {
    let mut dir = open_dir(CWD, home)?;
    for name in CONFIG {
        if make {
            match mkdirat(&dir, name, Mode::from_raw_mode(0o700)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
        }
        dir = open_dir(&dir, name)?;
    }
    Ok(dir)
}

/// A new file in `dir` to write the bookmarks to before they replace the
/// file: made by this call alone, under a name no other file has, the
/// person's alone. Returns its name and the file.
fn temporary(dir: &OwnedFd) -> io::Result<(String, OwnedFd)> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW;
    for _ in 0..MAX_TEMPORARY {
        let number = TEMPORARY.fetch_add(1, Ordering::Relaxed);
        let name = format!(".bookmarks.{}.{number}", std::process::id());
        match openat(
            dir,
            name.as_str(),
            flags | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        ) {
            Ok(file) => return Ok((name, file)),
            Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// `favorites` as a bookmarks file: a URI a line, its label after it.
pub(super) fn serialize(favorites: &[Favorite]) -> String {
    let mut text = String::new();
    for favorite in favorites {
        match favorite {
            Favorite::Applications => text.push_str(APPLICATIONS_URI),
            Favorite::Folder { path, label } => {
                text.push_str(&file_uri::encode(path));
                if let Some(label) = label {
                    text.push(' ');
                    text.push_str(label);
                }
            }
        }
        text.push('\n');
    }
    text
}

/// A bookmark's label as the sidebar shows it: UTF-8, on one line,
/// trimmed; none when nothing is left.
fn shown_label(bytes: &[u8]) -> Option<String> {
    let label: String = std::str::from_utf8(bytes)
        .ok()?
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let label = label.trim();
    (!label.is_empty()).then(|| label.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots() -> Roots {
        Roots {
            home: PathBuf::from("/home/seat"),
            files: PathBuf::from("/home/seat/Files"),
            folders: Vec::new(),
        }
    }

    #[test]
    fn bookmarks_keep_only_folders_in_the_home_once_each() {
        let text = b"file:///home/seat/Projects\n\
                     file:///home/seat/Desktop Work%20desk ignored\n\
                     applications:///\n\
                     file:///etc\n\
                     file:///home/seat/../../etc\n\
                     file:///home/seat/Projects/./a\n\
                     sftp://host/home/seat/x\n\
                     file:///home/seat/Projects\n\
                     file:///home/seat/Caf%C3%A9 Caf\xC3\xA9 \x07 \r\n\
                     file:///home/seat/Bad%ZZ\n";
        let folder = |path: &str, label: Option<&str>| Favorite::Folder {
            path: PathBuf::from(path),
            label: label.map(str::to_owned),
        };
        assert_eq!(
            roots().parse(text),
            [
                folder("/home/seat/Projects", None),
                folder("/home/seat/Desktop", Some("Work%20desk ignored")),
                Favorite::Applications,
                folder("/home/seat/Café", Some("Café")),
            ]
        );
    }

    /// A fresh home, deleted when dropped.
    struct Home(PathBuf);

    impl Home {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("hotseat-bookmarks-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("home");
            Self(path)
        }

        fn roots(&self) -> Roots {
            Roots {
                home: self.0.clone(),
                files: self.0.join("Files"),
                folders: ["Desktop", "Documents"].map(OsString::from).to_vec(),
            }
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn favorites_are_saved_as_the_persons_alone_and_read_back() {
        use std::os::unix::fs::PermissionsExt;
        let home = Home::new("saved");
        let roots = home.roots();
        let mut favorites = roots.defaults();
        favorites.push(Favorite::Folder {
            path: home.0.join("Projects"),
            label: Some("Work".to_owned()),
        });
        roots.save(&favorites).expect("saves");
        assert_eq!(roots.load(), favorites);
        let dir = home.0.join(".config/gtk-3.0");
        let mode = std::fs::metadata(dir.join(BOOKMARKS))
            .expect("there")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let left: Vec<_> = std::fs::read_dir(&dir)
            .expect("lists")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(left, [BOOKMARKS], "no temporary file is left");
    }

    #[test]
    fn bookmarks_behind_a_link_or_a_fifo_are_neither_read_nor_written() {
        let home = Home::new("links");
        let roots = home.roots();
        let elsewhere = Home::new("elsewhere");
        std::fs::create_dir_all(elsewhere.0.join("gtk-3.0")).expect("dir");
        std::fs::write(
            elsewhere.0.join("gtk-3.0/bookmarks"),
            format!("file://{}/Secret\n", home.0.display()),
        )
        .expect("writes");
        std::os::unix::fs::symlink(&elsewhere.0, home.0.join(".config")).expect("links");
        assert_eq!(
            roots.load(),
            roots.defaults(),
            "a linked .config isn't read"
        );
        assert!(roots.save(&roots.defaults()).is_err());
        assert_eq!(
            std::fs::read_to_string(elsewhere.0.join("gtk-3.0/bookmarks")).expect("kept"),
            format!("file://{}/Secret\n", home.0.display()),
            "nor written through"
        );
        std::fs::remove_file(home.0.join(".config")).expect("unlinks");
        std::fs::create_dir_all(home.0.join(".config/gtk-3.0")).expect("dir");
        let file = home.0.join(".config/gtk-3.0/bookmarks");
        std::os::unix::fs::symlink(elsewhere.0.join("gtk-3.0/bookmarks"), &file).expect("links");
        assert_eq!(roots.load(), roots.defaults(), "a linked file isn't read");
        std::fs::remove_file(&file).expect("unlinks");
        let made = std::process::Command::new("mkfifo")
            .arg(&file)
            .status()
            .expect("mkfifo runs");
        assert!(made.success(), "mkfifo makes the FIFO");
        assert_eq!(roots.load(), roots.defaults(), "a FIFO is never waited on");
        roots.save(&roots.defaults()).expect("replaces the FIFO");
        assert_eq!(roots.load(), roots.defaults());
    }

    #[test]
    fn one_folder_is_a_favorite_once_whatever_its_label() {
        let text = b"file:///home/seat/Projects Work\nfile:///home/seat/Projects Other\n";
        assert_eq!(
            roots().parse(text),
            [Favorite::Folder {
                path: PathBuf::from("/home/seat/Projects"),
                label: Some("Work".to_owned()),
            }]
        );
    }

    #[test]
    fn favorites_round_trip_through_the_file_with_their_labels() {
        let favorites = vec![
            Favorite::Folder {
                path: PathBuf::from("/home/seat/My Stuff"),
                label: Some("Stuff".to_owned()),
            },
            Favorite::Applications,
            Favorite::Folder {
                path: PathBuf::from("/home/seat/Files"),
                label: None,
            },
        ];
        let text = serialize(&favorites);
        assert_eq!(
            text,
            "file:///home/seat/My%20Stuff Stuff\napplications:///\nfile:///home/seat/Files\n"
        );
        assert_eq!(roots().parse(text.as_bytes()), favorites);
        let labels: Vec<String> = favorites.iter().map(Roots::label).collect();
        assert_eq!(labels, ["Stuff", "Applications", "Files"]);
    }

    #[test]
    fn saving_favorites_preserves_other_apps_bookmarks() {
        let dir =
            std::env::temp_dir().join(format!("hotseat-bookmarks-preserve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let gtk = dir.join(".config/gtk-3.0");
        std::fs::create_dir_all(&gtk).expect("mkdir");
        let roots = Roots {
            home: dir.clone(),
            files: dir.join("Files"),
            folders: Vec::new(),
        };
        let original = format!(
            "file://{}/Desktop\nsftp://example.com/share Remote\nfile:///mnt/archive Archive\n",
            dir.display()
        );
        std::fs::write(gtk.join("bookmarks"), original).expect("writes");
        roots.save(&[]).expect("saves");
        let after = std::fs::read_to_string(gtk.join("bookmarks")).expect("reads");
        assert!(
            after.contains("sftp://example.com/share Remote\n"),
            "{after}"
        );
        assert!(after.contains("file:///mnt/archive Archive\n"), "{after}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
