//! Folders watched for changes made anywhere, as a terminal, a download,
//! an archive extracted or a package installed makes them, through Linux's
//! `inotify`: its descriptor goes in the caller's own `poll`, so nothing
//! wakes while nothing changes.
//!
//! A folder (or file) is watched along every existing ancestor on the way to
//! it (only for moving or going, so unrelated activity in parents like `/tmp`
//! or `~` never wakes the watcher), plus the deepest existing folder before
//! it (filtered to the next name when missing, a file, or a link) or the
//! folder itself once it exists: renaming or replacing any parent re-arms the
//! watch on the new tree, and a missing folder is watched once it is made. A
//! burst of changes (a `tar` writing hundreds of files) is told once,
//! [`SETTLE`] after the first of them began. Links are never followed,
//! anywhere on the way: a path is walked from `/` one folder at a time, and a
//! link on it is watched as a name in the folder holding it. Elsewhere than
//! Linux nothing is watched, and nothing is told.

use std::os::fd::BorrowedFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// How long after a change the watcher waits for more before it tells of
/// them all at once.
pub const SETTLE: Duration = Duration::from_millis(100);

/// Folders and files watched for changes, and when the last ones are due
/// to be told.
#[derive(Debug)]
pub struct DirWatch {
    #[cfg(target_os = "linux")]
    inotify: Option<std::os::fd::OwnedFd>,
    /// What is watched, as asked.
    targets: Vec<PathBuf>,
    /// The watches standing for them: each one's descriptor and what events on
    /// it matter.
    #[cfg(target_os = "linux")]
    watches: Vec<(i32, linux::Watch)>,
    /// When the changes read are to be told.
    due: Option<Instant>,
}

impl Default for DirWatch {
    fn default() -> Self {
        Self::new()
    }
}

impl DirWatch {
    /// Watches nothing yet. Without `inotify` (out of instances, or not on
    /// Linux) it never tells of a change.
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            inotify: linux::init(),
            targets: Vec::new(),
            #[cfg(target_os = "linux")]
            watches: Vec::new(),
            due: None,
        }
    }

    /// Watches `paths`, in place of what was watched.
    pub fn set_paths(&mut self, paths: Vec<PathBuf>) {
        if paths != self.targets {
            self.targets = paths;
            self.arm();
        }
    }

    /// What to `poll` for reading, when anything can be watched.
    #[must_use]
    pub fn fd(&self) -> Option<BorrowedFd<'_>> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsFd;
            self.inotify.as_ref().map(AsFd::as_fd)
        }
        #[cfg(not(target_os = "linux"))]
        None
    }

    /// Reads every change waiting, once [`DirWatch::fd`] is readable, and
    /// watches again what was made, moved or deleted. Returns whether any
    /// watched thing changed, or so many did that some were lost: they
    /// are due [`SETTLE`] after the first.
    pub fn drain(&mut self) -> bool {
        if !self.read() {
            return false;
        }
        self.arm();
        self.due.get_or_insert_with(|| Instant::now() + SETTLE);
        true
    }

    /// When the changes read are due to be told, for the caller's `poll`
    /// to wake then.
    #[must_use]
    pub const fn due(&self) -> Option<Instant> {
        self.due
    }

    /// Whether changes read are due by `now`, once: the caller reads what
    /// it watches again.
    pub fn take_due(&mut self, now: Instant) -> bool {
        let due = self.due.is_some_and(|due| due <= now);
        if due {
            self.due = None;
        }
        due
    }

    #[cfg(target_os = "linux")]
    fn read(&self) -> bool {
        self.inotify
            .as_ref()
            .is_some_and(|inotify| linux::drain(inotify, &self.watches))
    }

    #[cfg(not(target_os = "linux"))]
    #[expect(clippy::unused_self, reason = "nothing is watched off Linux")]
    const fn read(&self) -> bool {
        false
    }

    #[cfg_attr(
        not(target_os = "linux"),
        expect(clippy::unused_self, reason = "nothing is watched off Linux")
    )]
    fn arm(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(inotify) = &self.inotify {
            self.watches = linux::arm(inotify, &self.targets, &self.watches);
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;
    use std::ffi::{OsStr, OsString};
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Component, Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};

    use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
    use rustix::fs::{self, Mode, OFlags};
    use rustix::io::Errno;

    /// What changes a folder or child watch tells of: names made, deleted,
    /// moved in or out, files written or their permissions changed, and the
    /// folder itself deleted or moved. Only folders, each one already open:
    /// `/proc/self/fd` names it.
    const FLAGS: WatchFlags = WatchFlags::CREATE
        .union(WatchFlags::DELETE)
        .union(WatchFlags::MOVED_FROM)
        .union(WatchFlags::MOVED_TO)
        .union(WatchFlags::CLOSE_WRITE)
        .union(WatchFlags::ATTRIB)
        .union(WatchFlags::DELETE_SELF)
        .union(WatchFlags::MOVE_SELF)
        .union(WatchFlags::ONLYDIR);
    /// What changes an existing ancestor folder on the way to a target tells
    /// of: only itself moving or going, so unrelated activity in parents like
    /// `/tmp` or `~` never wakes the watcher.
    const ANCESTOR_FLAGS: WatchFlags = WatchFlags::DELETE_SELF
        .union(WatchFlags::MOVE_SELF)
        .union(WatchFlags::ONLYDIR);
    /// How each folder on the way to a target is opened: never through a
    /// link.
    const DIR: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    /// Whether running out of watches was told, which is told once.
    static WARNED: AtomicBool = AtomicBool::new(false);
    /// Room for many events at once: one is 16 bytes and a name of at
    /// most 256.
    const BUFFER: usize = 4096;

    /// What a single watch descriptor stands for.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) enum Watch {
        /// The target folder itself: any change inside or to it.
        Folder,
        /// The deepest existing folder before a missing/file/link target:
        /// changes to that one child name, or this folder moving/going.
        Child(OsString),
        /// An existing ancestor above the deepest folder: only itself moving,
        /// going or unmounting.
        Ancestor,
    }

    pub(super) fn init() -> Option<OwnedFd> {
        inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)
            .inspect_err(|error| tracing::warn!(%error, "folders can't be watched for changes"))
            .ok()
    }

    /// Watches each of `targets` (absolute) and every existing ancestor along
    /// the way to it, keeping at most two directory descriptors open at once,
    /// and lets go of the watches in `old` no longer needed.
    pub(super) fn arm(
        inotify: &OwnedFd,
        targets: &[PathBuf],
        old: &[(i32, Watch)],
    ) -> Vec<(i32, Watch)> {
        let mut watches = Vec::new();
        // Per `(st_dev, st_ino)` armed during this call: `(wd, has_full_flags)`.
        // Prevents an ancestor visit from downgrading a folder/child watch and
        // avoids redundant `add_watch` syscalls on shared parents.
        let mut armed: HashMap<(u64, u64), (i32, bool)> = HashMap::new();
        for target in targets {
            walk_target(target, |folder, watch| {
                let is_full = !matches!(watch, Watch::Ancestor);
                let inode = fs::fstat(folder)
                    .ok()
                    .map(|stat| (stat.st_dev, stat.st_ino));
                let wd = match inode.and_then(|key| armed.get(&key).copied()) {
                    Some((wd, true)) => {
                        if !is_full {
                            return;
                        }
                        wd
                    }
                    Some((_, false)) if !is_full => return,
                    _ => {
                        // The folder open, not its path, is watched: nothing on
                        // the way can be swapped for a link meanwhile.
                        let path = PathBuf::from(format!("/proc/self/fd/{}", folder.as_raw_fd()));
                        let flags = if is_full { FLAGS } else { ANCESTOR_FLAGS };
                        match inotify::add_watch(inotify, &path, flags) {
                            Ok(wd) => {
                                if let Some(key) = inode {
                                    armed.insert(key, (wd, is_full));
                                }
                                wd
                            }
                            Err(Errno::NOSPC) => {
                                if !WARNED.swap(true, Ordering::Relaxed) {
                                    tracing::warn!(
                                        "out of inotify watches: some folders aren't watched for changes"
                                    );
                                }
                                return;
                            }
                            // Gone meanwhile: what made it so is told, and arms again.
                            Err(_) => return,
                        }
                    }
                };
                let entry = (wd, watch);
                if !watches.contains(&entry) {
                    watches.push(entry);
                }
            });
        }
        for (wd, _) in old {
            if !watches.iter().any(|(kept, _)| kept == wd) {
                // A watch the kernel let go already, with its folder, is
                // no longer there to remove.
                inotify::remove_watch(inotify, *wd).ok();
            }
        }
        watches
    }

    /// Walks from `/` to `target` without following a link, calling `visit`
    /// with each open directory and its [`Watch`] role while keeping at most
    /// two descriptors open at once. Does nothing for relative paths or `..`.
    fn walk_target(target: &Path, mut visit: impl FnMut(&OwnedFd, Watch)) {
        let mut parts = target.components();
        if parts.next() != Some(Component::RootDir) {
            return;
        }
        let mut names = Vec::new();
        for part in parts {
            match part {
                Component::Normal(name) => names.push(name),
                Component::CurDir => {}
                Component::RootDir | Component::Prefix(_) | Component::ParentDir => return,
            }
        }
        let Ok(mut folder) = fs::open("/", DIR, Mode::empty()) else {
            return;
        };
        for name in names {
            // A link (`ELOOP`), a file (`ENOTDIR`) or nothing there yet.
            let Ok(next) = fs::openat(&folder, name, DIR, Mode::empty()) else {
                visit(&folder, Watch::Child(name.to_owned()));
                return;
            };
            visit(&folder, Watch::Ancestor);
            folder = next;
        }
        visit(&folder, Watch::Folder);
    }

    /// Reads every event waiting; returns whether any told of a change to
    /// what `watches` watch.
    pub(super) fn drain(inotify: &OwnedFd, watches: &[(i32, Watch)]) -> bool {
        let mut buffer = [MaybeUninit::<u8>::uninit(); BUFFER];
        let mut reader = inotify::Reader::new(inotify, &mut buffer);
        let mut changed = false;
        loop {
            match reader.next() {
                Ok(event) => {
                    let events = event.events();
                    let name = event
                        .file_name()
                        .map(|name| OsStr::from_bytes(name.to_bytes()));
                    let moved_or_gone = events.intersects(
                        ReadFlags::DELETE_SELF | ReadFlags::MOVE_SELF | ReadFlags::UNMOUNT,
                    );
                    changed |= events.contains(ReadFlags::QUEUE_OVERFLOW)
                        || (!events.contains(ReadFlags::IGNORED)
                            && watches.iter().any(|(wd, watch)| {
                                *wd == event.wd()
                                    && match (watch, name) {
                                        (Watch::Folder, _) => true,
                                        (Watch::Child(child), Some(name)) => child == name,
                                        (Watch::Child(_), None) | (Watch::Ancestor, _) => {
                                            moved_or_gone
                                        }
                                    }
                            }));
                }
                Err(Errno::INTR) => {}
                // `WOULDBLOCK` once all are read.
                Err(_) => return changed,
            }
        }
    }
}

#[cfg(test)]
#[cfg(target_os = "linux")]
pub(crate) mod tests {
    use std::fs;
    use std::time::Duration;

    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("hotseat-watch-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("made");
            Self(path)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Whether the watch's descriptor turns readable within `wait`.
    pub(crate) fn readable(watch: &DirWatch, wait: Duration) -> bool {
        let fd = watch.fd().expect("inotify");
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        let timeout = Timespec {
            tv_sec: i64::try_from(wait.as_secs()).expect("seconds"),
            tv_nsec: i64::from(wait.subsec_nanos()),
        };
        poll(&mut fds, Some(&timeout)).expect("polls") > 0
    }

    /// Whether `change` is told within `wait`: the descriptor wakes and
    /// the drain finds it.
    fn told_within(watch: &mut DirWatch, wait: Duration, change: impl FnOnce()) -> bool {
        change();
        readable(watch, wait) && watch.drain()
    }

    fn told(watch: &mut DirWatch, change: impl FnOnce()) -> bool {
        told_within(watch, Duration::from_secs(2), change)
    }

    fn quiet(watch: &mut DirWatch, change: impl FnOnce()) -> bool {
        !told_within(watch, Duration::from_millis(100), change)
    }

    #[test]
    fn files_made_renamed_and_deleted_are_told() {
        let dir = Dir::new("changes");
        let mut watch = DirWatch::new();
        watch.set_paths(vec![dir.0.clone()]);
        assert!(!readable(&watch, Duration::from_millis(50)), "idle");
        assert!(told(&mut watch, || fs::write(dir.0.join("a"), "a").expect("w")));
        assert!(told(&mut watch, || {
            fs::rename(dir.0.join("a"), dir.0.join("b")).expect("renamed");
        }));
        assert!(told(&mut watch, || fs::remove_file(dir.0.join("b")).expect("rm")));
        assert!(!readable(&watch, Duration::from_millis(50)), "drained");
        let due = watch.due().expect("due");
        assert!(
            !watch.take_due(due.checked_sub(Duration::from_millis(1)).expect("earlier")),
            "settling"
        );
        assert!(watch.take_due(due));
        assert!(!watch.take_due(due), "told once");
    }

    #[test]
    fn a_missing_folder_is_watched_from_its_ancestor_until_made() {
        let dir = Dir::new("missing");
        let target = dir.0.join("share/applications");
        let mut watch = DirWatch::new();
        watch.set_paths(vec![target.clone()]);
        // A name beside the way there isn't the target's.
        assert!(quiet(&mut watch, || fs::write(dir.0.join("other"), "")
            .expect("w")));
        assert!(told(&mut watch, || fs::create_dir(dir.0.join("share"))
            .expect("mk")));
        assert!(told(&mut watch, || fs::create_dir(&target).expect("mk")));
        // Watched itself now, its ancestors quiet.
        assert!(quiet(&mut watch, || {
            fs::write(dir.0.join("share/other"), "").expect("w");
        }));
        assert!(told(&mut watch, || {
            fs::write(target.join("app.desktop"), "").expect("w");
        }));
        // Deleted and made again, it is watched again.
        assert!(told(&mut watch, || fs::remove_dir_all(&target).expect("rm")));
        assert!(told(&mut watch, || fs::create_dir(&target).expect("mk")));
        assert!(told(&mut watch, || fs::write(target.join("x"), "").expect("w")));
    }

    #[test]
    fn a_file_is_watched_through_its_folder() {
        let dir = Dir::new("file");
        let list = dir.0.join("mimeapps.list");
        let mut watch = DirWatch::new();
        watch.set_paths(vec![list.clone()]);
        assert!(told(&mut watch, || fs::write(&list, "[Default]").expect("w")));
        assert!(quiet(&mut watch, || fs::write(dir.0.join("x"), "").expect("w")));
    }

    #[test]
    fn a_linked_folder_is_not_followed() {
        let dir = Dir::new("link");
        let real = dir.0.join("real");
        fs::create_dir(&real).expect("mk");
        let link = dir.0.join("link");
        std::os::unix::fs::symlink(&real, &link).expect("link");
        let mut watch = DirWatch::new();
        watch.set_paths(vec![link]);
        assert!(quiet(&mut watch, || fs::write(real.join("x"), "").expect("w")));
    }

    #[test]
    fn a_link_on_the_way_is_not_followed() {
        let dir = Dir::new("through");
        let real = dir.0.join("real");
        fs::create_dir_all(real.join("sub")).expect("mk");
        let link = dir.0.join("link");
        std::os::unix::fs::symlink(&real, &link).expect("link");
        let mut watch = DirWatch::new();
        watch.set_paths(vec![link.join("sub")]);
        // What the link points to isn't watched, nor what is beside it.
        assert!(quiet(&mut watch, || {
            fs::write(real.join("sub/x"), "").expect("w");
        }));
        assert!(quiet(&mut watch, || fs::write(real.join("y"), "").expect("w")));
        assert!(quiet(&mut watch, || fs::write(dir.0.join("z"), "").expect("w")));
        // The link itself, replaced, is.
        assert!(told(&mut watch, || fs::remove_file(&link).expect("rm")));
        assert!(told(&mut watch, || fs::create_dir(&link).expect("mk")));
    }

    #[test]
    fn renaming_a_parent_folder_rearms_the_watch() {
        let dir = Dir::new("parent-rename");
        let share = dir.0.join("share");
        let target = share.join("applications");
        fs::create_dir_all(&target).expect("mk");
        let mut watch = DirWatch::new();
        watch.set_paths(vec![target.clone()]);

        // Moving an ancestor aside tells of the change and drops the old tree.
        let moved = dir.0.join("share.old");
        assert!(told(&mut watch, || fs::rename(&share, &moved).expect("mv")));
        assert!(quiet(&mut watch, || {
            fs::write(moved.join("applications/old.desktop"), "").expect("w");
        }));

        // Recreating the tree re-arms on the new target folder.
        assert!(told(&mut watch, || fs::create_dir_all(&target).expect("mk")));
        assert!(told(&mut watch, || {
            fs::write(target.join("new.desktop"), "").expect("w");
        }));
    }
}
