//! The browser's profile, readied for a cold start that opens only the
//! page asked for.
//!
//! Chromium reopens the last session's tabs, and offers to restore them
//! after it was stopped mid-run. Before a `launch` with a page starts it
//! afresh, the guest removes the session files and marks the last exit
//! clean, leaving cookies, logins, bookmarks and site storage as they are.
//!
//! The guest writes as root into the apps' user's home, so nothing is
//! followed: each folder from the home down is opened refusing a link and
//! must be the user's,
//! `Preferences` is read only as a small regular file of theirs, and its
//! replacement is written to a file of its own, given to them, then
//! renamed over it.

use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, Dir, Mode, OFlags, fstat, openat, renameat, statat, unlinkat};
use rustix::io::Errno;
use serde_json::{Map, Value};

use crate::apps;
use crate::init::SeatUser;

/// The browser's user data folder, under the apps' home.
const USER_DATA: [&str; 2] = [".config", "hotseat-chromium"];
/// Chromium's profile lock symlink in the user data folder, created while
/// a browser process owns the profile and removed on clean shutdown.
const SINGLETON_LOCK: &str = "SingletonLock";
/// The profile within it.
const PROFILE: &str = "Default";
/// Where the profile keeps its sessions.
const SESSIONS: &str = "Sessions";
/// The session files' prefixes: the last run's windows and tabs.
const SESSION_FILES: [&[u8]; 2] = [b"Session_", b"Tabs_"];
const PREFERENCES: &str = "Preferences";
/// What a new `Preferences` is called until it is renamed into place.
const PREFERENCES_TEMP: &str = "Preferences.hotseat-new";
/// The largest `Preferences` read.
const MAX_PREFERENCES_LEN: u64 = 8 * 1024 * 1024;

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// The browser's user data folder in the apps' `home`.
#[must_use]
pub fn user_data_dir(home: &Path) -> PathBuf {
    USER_DATA
        .iter()
        .fold(home.to_path_buf(), |dir, name| dir.join(name))
}

/// Whether Chromium's profile lock (`SingletonLock`) is present in the
/// browser's user data folder in `home`, refusing symlinks and foreign
/// owners along the path.
///
/// # Errors
///
/// When a link or another user's folder is in the way, or the folder can't
/// be read.
pub fn is_locked(home: &Path, user: Option<SeatUser>) -> io::Result<bool> {
    let Some(user_data) = open_user_data(home, user)? else {
        return Ok(false);
    };
    match statat(&user_data, SINGLETON_LOCK, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(Errno::NOENT) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Removes the last session from the browser's profile in the apps'
/// `home` and marks its last exit clean, so the browser starts with only
/// the page it is given. A profile not made yet is ready as it is. `user`
/// is the apps' user, when the guest writes on their behalf.
///
/// # Errors
///
/// When a link or another user's folder or file is in the way, or the
/// profile can't be read or written.
pub fn forget_last_session(home: &Path, user: Option<SeatUser>) -> io::Result<()> {
    let Some(user_data) = open_user_data(home, user)? else {
        return Ok(());
    };
    let Some(profile) = open_dir(&user_data, PROFILE, user)? else {
        return Ok(());
    };
    if let Some(sessions) = open_dir(&profile, SESSIONS, user)? {
        remove_sessions(&sessions)?;
    }
    mark_clean_exit(&profile, user)
}

/// Opens the browser's user data folder in `home`, refusing links or
/// another user's folder at every component; `None` if it doesn't exist.
fn open_user_data(home: &Path, user: Option<SeatUser>) -> io::Result<Option<OwnedFd>> {
    let mut dir = rustix::fs::open(home, DIR_FLAGS, Mode::empty())?;
    owned(&dir, user)?;
    for name in USER_DATA {
        let Some(next) = open_dir(&dir, name, user)? else {
            return Ok(None);
        };
        dir = next;
    }
    Ok(Some(dir))
}

/// The folder `name` in `dir`, refusing a link or a folder not `user`'s;
/// `None` when there is none.
fn open_dir(dir: &OwnedFd, name: &str, user: Option<SeatUser>) -> io::Result<Option<OwnedFd>> {
    let opened = found(openat(dir, name, DIR_FLAGS, Mode::empty()))?;
    if let Some(fd) = &opened {
        owned(fd, user)?;
    }
    Ok(opened)
}

/// `None` for a file that isn't there.
fn found<T>(opened: Result<T, Errno>) -> io::Result<Option<T>> {
    match opened {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Refuses `fd` unless it is `user`'s.
fn owned(fd: impl AsFd, user: Option<SeatUser>) -> io::Result<()> {
    match user {
        Some(user) if fstat(fd)?.st_uid != user.uid => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the browser's profile isn't the apps' user's",
        )),
        _ => Ok(()),
    }
}

/// Removes the session files in `sessions`.
fn remove_sessions(sessions: &OwnedFd) -> io::Result<()> {
    for entry in Dir::read_from(sessions)? {
        let name = entry?.file_name().to_owned();
        let bytes = name.to_bytes();
        if !SESSION_FILES.iter().any(|prefix| bytes.starts_with(prefix)) {
            continue;
        }
        match unlinkat(sessions, name.as_c_str(), AtFlags::empty()) {
            // Gone already, or a folder, which no session is.
            Ok(()) | Err(Errno::NOENT | Errno::ISDIR) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Sets `profile.exit_type` to `Normal` and `profile.exited_cleanly` in
/// the profile's `Preferences`, keeping everything else; a profile without
/// them is left alone.
fn mark_clean_exit(profile: &OwnedFd, user: Option<SeatUser>) -> io::Result<()> {
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let Some(file) = found(openat(profile, PREFERENCES, flags, Mode::empty()))? else {
        return Ok(());
    };
    owned(&file, user)?;
    let bytes = apps::read_limited(File::from(file), MAX_PREFERENCES_LEN)
        .ok_or_else(|| invalid("Preferences isn't a small regular file"))?;
    let mut preferences: Value = serde_json::from_slice(&bytes)?;
    let state = preferences
        .as_object_mut()
        .map(|preferences| {
            preferences
                .entry("profile")
                .or_insert_with(|| Value::Object(Map::new()))
        })
        .and_then(Value::as_object_mut)
        .ok_or_else(|| invalid("Preferences isn't a JSON object"))?;
    let clean = [
        ("exit_type", Value::from("Normal")),
        ("exited_cleanly", Value::from(true)),
    ];
    if clean
        .iter()
        .all(|(key, value)| state.get(*key) == Some(value))
    {
        return Ok(());
    }
    for (key, value) in clean {
        state.insert(key.to_owned(), value);
    }
    replace_preferences(profile, &serde_json::to_vec(&preferences)?, user)
}

/// Replaces the `Preferences` in `profile` with `bytes`: written to a new
/// file, given to `user`, then renamed over it.
fn replace_preferences(profile: &OwnedFd, bytes: &[u8], user: Option<SeatUser>) -> io::Result<()> {
    match unlinkat(profile, PREFERENCES_TEMP, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(error) => return Err(error.into()),
    }
    let mut file = File::from(openat(
        profile,
        PREFERENCES_TEMP,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?);
    let written = user
        .map_or(Ok(()), |user| {
            std::os::unix::fs::fchown(&file, Some(user.uid), Some(user.gid))
        })
        .and_then(|()| file.write_all(bytes))
        .and_then(|()| file.sync_all())
        .and_then(|()| {
            renameat(profile, PREFERENCES_TEMP, profile, PREFERENCES).map_err(io::Error::from)
        });
    if written.is_err() {
        // Best effort: the next launch removes it too.
        let _ = unlinkat(profile, PREFERENCES_TEMP, AtFlags::empty());
    }
    written
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_owned())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, symlink};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    use serde_json::json;

    use super::*;

    /// A fresh, empty folder.
    fn temp_dir() -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "hs-profile-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("made");
        dir
    }

    /// A home whose profile was left by a browser stopped mid-run, with
    /// two tabs to restore, a login and a site's storage.
    fn crashed_profile() -> PathBuf {
        let dir = temp_dir();
        let profile = profile(&dir);
        fs::create_dir_all(profile.join("Sessions")).expect("made");
        fs::create_dir_all(profile.join("Local Storage/leveldb")).expect("made");
        for name in ["Session_13370001", "Tabs_13370001", "Apps_13370001"] {
            fs::write(profile.join("Sessions").join(name), b"SNSS").expect("written");
        }
        fs::write(profile.join("Cookies"), b"cookies").expect("written");
        fs::write(profile.join("Login Data"), b"logins").expect("written");
        fs::write(profile.join("Bookmarks"), b"{}").expect("written");
        fs::write(profile.join("Local Storage/leveldb/000003.log"), b"storage").expect("written");
        let preferences = json!({
            "browser": { "has_seen_welcome_page": true },
            "profile": { "exit_type": "Crashed", "exited_cleanly": false, "name": "Seat" }
        });
        fs::write(profile.join(PREFERENCES), preferences.to_string()).expect("written");
        dir
    }

    fn me() -> SeatUser {
        SeatUser {
            uid: rustix::process::getuid().as_raw(),
            gid: rustix::process::getgid().as_raw(),
        }
    }

    fn profile(home: &Path) -> PathBuf {
        user_data_dir(home).join(PROFILE)
    }

    fn preferences(home: &Path) -> Value {
        serde_json::from_slice(&fs::read(profile(home).join(PREFERENCES)).expect("read"))
            .expect("JSON")
    }

    #[test]
    fn the_last_session_goes_and_everything_else_stays() {
        let dir = crashed_profile();
        forget_last_session(&dir, Some(me())).expect("forgotten");
        let profile = profile(&dir);
        let mut left: Vec<_> = fs::read_dir(profile.join("Sessions"))
            .expect("listed")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["Apps_13370001"]);
        for (name, bytes) in [
            ("Cookies", &b"cookies"[..]),
            ("Login Data", b"logins"),
            ("Bookmarks", b"{}"),
            ("Local Storage/leveldb/000003.log", b"storage"),
        ] {
            assert_eq!(fs::read(profile.join(name)).expect("kept"), bytes, "{name}");
        }
        assert_eq!(
            preferences(&dir),
            json!({
                "browser": { "has_seen_welcome_page": true },
                "profile": { "exit_type": "Normal", "exited_cleanly": true, "name": "Seat" }
            })
        );
        let mode = fs::metadata(profile.join(PREFERENCES))
            .expect("stat")
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!profile.join(PREFERENCES_TEMP).exists());
    }

    #[test]
    fn a_clean_or_missing_profile_is_left_alone() {
        let empty = temp_dir();
        forget_last_session(&empty, None).expect("nothing to do");
        assert_eq!(fs::read_dir(&empty).expect("listed").count(), 0);

        let dir = crashed_profile();
        forget_last_session(&dir, None).expect("forgotten");
        let path = profile(&dir).join(PREFERENCES);
        let before = fs::metadata(&path).expect("stat").ino();
        forget_last_session(&dir, None).expect("forgotten again");
        assert_eq!(fs::metadata(&path).expect("stat").ino(), before);
    }

    #[test]
    fn links_are_never_followed() {
        // Sessions pointing elsewhere: the files there stay.
        let dir = crashed_profile();
        let elsewhere = temp_dir();
        fs::write(elsewhere.join("Session_1"), b"keep").expect("written");
        let sessions = profile(&dir).join("Sessions");
        fs::remove_dir_all(&sessions).expect("removed");
        symlink(&elsewhere, &sessions).expect("linked");
        assert!(forget_last_session(&dir, None).is_err());
        assert_eq!(
            fs::read(elsewhere.join("Session_1")).expect("kept"),
            b"keep"
        );

        // Preferences pointing elsewhere: that file stays as it was.
        let dir = crashed_profile();
        let target = elsewhere.join("Preferences");
        let crashed = json!({ "profile": { "exit_type": "Crashed" } }).to_string();
        fs::write(&target, &crashed).expect("written");
        let path = profile(&dir).join(PREFERENCES);
        fs::remove_file(&path).expect("removed");
        symlink(&target, &path).expect("linked");
        assert!(forget_last_session(&dir, None).is_err());
        assert_eq!(fs::read_to_string(&target).expect("kept"), crashed);
        assert!(fs::symlink_metadata(&path).expect("stat").is_symlink());

        // `.config` pointing outside the home: the profile there stays.
        let home = temp_dir();
        let outside = crashed_profile();
        symlink(outside.join(".config"), home.join(".config")).expect("linked");
        assert!(forget_last_session(&home, None).is_err());
        assert!(profile(&outside).join("Sessions/Session_13370001").exists());
        assert_eq!(preferences(&outside)["profile"]["exit_type"], "Crashed");

        // A link as the home itself.
        let link = temp_dir().join("link");
        symlink(crashed_profile(), &link).expect("linked");
        assert!(forget_last_session(&link, None).is_err());
    }

    #[test]
    fn another_users_profile_is_refused_untouched() {
        let dir = crashed_profile();
        let stranger = SeatUser {
            uid: me().uid.wrapping_add(1),
            gid: me().gid,
        };
        assert!(forget_last_session(&dir, Some(stranger)).is_err());
        assert!(profile(&dir).join("Sessions/Session_13370001").exists());
        assert_eq!(preferences(&dir)["profile"]["exit_type"], "Crashed");
    }

    #[test]
    fn singleton_lock_reports_whether_a_browser_holds_the_profile() {
        let dir = crashed_profile();
        assert!(!is_locked(&dir, Some(me())).expect("unlocked"));
        symlink("seat-1234", user_data_dir(&dir).join(SINGLETON_LOCK)).expect("locked");
        assert!(is_locked(&dir, Some(me())).expect("locked"));
    }
}
