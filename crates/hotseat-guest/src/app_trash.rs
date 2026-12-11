//! Apps the person moves to the Trash from Files' Applications view, and
//! what deleting them from it removes.
//!
//! An app is the person's own when its entry is in their home
//! ([`Removal::Entry`]): that entry itself goes to the Trash, so restoring
//! it brings the app back, and deleting it for good also clears the
//! app's folders in the home's data folders ([`sweep_data`]).
//!
//! An app the app container's root installed ([`Removal::Package`]) is a
//! package's: a copy of its entry goes to the Trash, showing the app there
//! by its name and icon, and an entry that hides it ([`HIDDEN`]) takes its
//! place in the person's own applications. Restoring the copy takes the
//! hiding entry away; deleting it uninstalls the package
//! ([`crate::install_app::run_uninstall`]). The Seat image's own apps
//! stay.
//!
//! Everything here runs as the apps' user in their own home: what is read
//! and removed is theirs alone.
//!
//! [`Removal::Entry`]: crate::apps::Removal::Entry
//! [`Removal::Package`]: crate::apps::Removal::Package

use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, CWD, FileType, statat};

use crate::files::open_dir;
use crate::trash::{self, TrashEntry};
use crate::ui::read_file::{read_regular, read_regular_confined};

/// What hides a package's app in the person's own applications while the
/// copy of its entry is in the Trash: an entry the Desktop Entry
/// Specification has as deleted. Only an entry of exactly these words is
/// ever taken away again.
pub const HIDDEN: &str = "[Desktop Entry]\n\
    # In the Trash: restoring it shows the app again, deleting it uninstalls it.\n\
    Type=Application\nName=Hidden\nHidden=true\n";
/// The largest entry copied.
const MAX_ENTRY: u64 = 64 * 1024;
/// Where the person's own entries are in the home.
const APPLICATIONS: &str = ".local/share/applications";
/// The home's data folders an app keeps its own folder in, by its name.
const DATA: [&str; 3] = [".config", ".cache", ".local/share"];
/// What those folders hold that is never one app's own.
const SHARED: &[&str] = &[
    "applications",
    "autostart",
    "dconf",
    "fonts",
    "hotseat",
    "hotseat-drops",
    "icons",
    "keyrings",
    "mime",
    "systemd",
    "themes",
    "Trash",
];

/// An app in the Trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashedApp {
    /// Its desktop file id.
    pub id: String,
    /// Whether it is a package's, hidden while the copy of its entry is in
    /// the Trash; else the person's own entry.
    pub package: bool,
}

/// Hides the package's app `id`, whose entry is at `entry`: a copy of
/// its entry goes to the Trash of `home`, and [`HIDDEN`] takes its place
/// in the person's own applications.
///
/// # Errors
///
/// When `id` is no plain name, the entry can't be read, the person has an
/// entry of that name already, or the copy can't be made or moved.
pub fn hide_package(home: &Path, id: &str, entry: &Path) -> io::Result<()> {
    let path = own_entry(home, id)?;
    let read = read_regular(entry, MAX_ENTRY)?;
    if read.truncated {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "its entry is too large",
        ));
    }
    fs::create_dir_all(home.join(APPLICATIONS))?;
    write_new(&path, &read.bytes)?;
    if let Err(error) = trash::move_to_trash(home, &path) {
        let _ = fs::remove_file(&path);
        return Err(error);
    }
    write_new(&path, HIDDEN.as_bytes())
}

/// Shows the package's app `id` again, taking away what hid it, when that
/// is [`HIDDEN`] and nothing else.
///
/// # Errors
///
/// When `id` is no plain name, or what hid it can't be removed.
pub fn unhide(home: &Path, id: &str) -> io::Result<()> {
    let path = own_entry(home, id)?;
    if is_hiding(&path) {
        fs::remove_file(&path)?;
    }
    Ok(())
}

/// The app the Trash's `item` of `home` is, if it is one: an entry that
/// was in the person's own applications, a package's when [`HIDDEN`] is
/// in its place.
#[must_use]
pub fn trashed_app(home: &Path, item: &TrashEntry) -> Option<TrashedApp> {
    trashed_app_inner(home, item, None, false)
}

/// Like [`trashed_app`], confining the `HIDDEN` check below `home` without
/// following links and requiring `owner_uid` when given, as called from the
/// root compositor.
#[must_use]
pub(crate) fn trashed_app_confined(
    home: &Path,
    item: &TrashEntry,
    owner_uid: Option<u32>,
) -> Option<TrashedApp> {
    trashed_app_inner(home, item, owner_uid, true)
}

fn trashed_app_inner(
    home: &Path,
    item: &TrashEntry,
    owner_uid: Option<u32>,
    confined: bool,
) -> Option<TrashedApp> {
    let id = item
        .original
        .file_name()?
        .to_str()?
        .strip_suffix(".desktop")?;
    let parent = item.original.parent()?;
    if parent != home.join(APPLICATIONS) {
        return None;
    }
    let package = if confined {
        read_regular_confined(home, &item.original, owner_uid, MAX_ENTRY)
            .is_ok_and(|read| read.bytes == HIDDEN.as_bytes())
    } else {
        is_hiding(&item.original)
    };
    Some(TrashedApp {
        id: id.to_owned(),
        package,
    })
}

/// Deletes the folders called `names` in the home's data folders, each a
/// plain name and none a folder apps share ([`SHARED`]): what an app
/// removed for good kept there. Nothing on the way is a link, and a link
/// in a folder's place is left alone.
pub fn sweep_data(home: &Path, names: &[&str]) {
    let names = names.iter().filter(|name| {
        !name.is_empty() && !name.starts_with('.') && !name.contains('/') && !SHARED.contains(name)
    });
    for name in names {
        let Ok(name) = CString::new(name.as_bytes()) else {
            continue;
        };
        for data in DATA {
            let folder = open_dir(CWD, home.as_os_str()).ok().and_then(|mut dir| {
                for segment in Path::new(data) {
                    dir = open_dir(&dir, segment).ok()?;
                }
                Some(dir)
            });
            let Some(folder) = folder else {
                continue;
            };
            let is_folder = statat(&folder, name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW)
                .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Directory);
            if is_folder && let Err(error) = trash::remove_at(&folder, &name, 0) {
                tracing::warn!(%error, data, "an app's folder couldn't be cleared");
            }
        }
    }
}

/// The person's own entry for the app `id`, a plain name.
fn own_entry(home: &Path, id: &str) -> io::Result<PathBuf> {
    let plain = !id.is_empty() && !id.starts_with('.') && !id.contains(['/', '\0']);
    if !plain {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not an app's name",
        ));
    }
    Ok(home.join(APPLICATIONS).join(format!("{id}.desktop")))
}

/// Whether the file at `path` is [`HIDDEN`], itself and no link.
fn is_hiding(path: &Path) -> bool {
    read_regular(path, MAX_ENTRY).is_ok_and(|read| read.bytes == HIDDEN.as_bytes())
}

/// Writes `bytes` to a new file at `path`, never through a link.
fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?
        .write_all(bytes)
}

#[cfg(test)]
mod tests;
