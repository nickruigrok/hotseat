//! A folder in Quick Look: what it holds in Files' own table
//! ([`Table`]), sorted by a click on a column's header, its folders
//! opening in place under their chevrons, by a double click or the arrow
//! keys, and the header above naming how many items it holds, how much
//! they weigh and when it changed.
//!
//! The table is read at once, as the window opens. The size of the whole
//! tree is summed on a thread of its own ([`Counter`]), which wakes the
//! window through a pipe as [`crate::install_app`]'s does, so a huge tree
//! never holds it up: at most [`MAX_COUNTED`] items, depth first, with
//! only the folders on the way down open, and never through a link. What
//! couldn't be counted makes the size "at least" it.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Instant, SystemTime};

use rustix::fs::{AtFlags, CWD, Dir, FileType, fstat, statat};
use rustix::io::Errno;
use tiny_skia::Pixmap;

use crate::apps;
use crate::damage::Rect;
use crate::files::open_dir;
use crate::files_app::table::{self, Press, RowLook, Selected, Spot, Table};
use crate::files_app::{
    Column, Entry, MAX_COUNTED, arrange, items, modified_label, size_label, stat_mtime,
};
use crate::shell::{Palette, to_f32};
use crate::time_zone::TimeZone;
use crate::ui::draw::LabelCache;
use crate::ui::icons::Glyph;
use crate::ui::motion::SmoothScroll;
use crate::ui::thumbnails::Thumbnails;
use crate::ui::widgets::Ui;
use crate::wayland::keys::{
    CONTROL, KEY_DOWN, KEY_END, KEY_HOME, KEY_LEFT, KEY_PAGEDOWN, KEY_PAGEUP, KEY_RIGHT, KEY_UP,
    SHIFT,
};

/// The deepest folder the size is summed in: as many folders are open
/// at once, at most.
const MAX_DEPTH: usize = 64;

/// A folder's look: its table, and how much its tree weighs.
#[derive(Debug)]
pub struct FolderLook {
    /// The pinned folder descriptor, opened without following links so a
    /// later path swap can never redirect refreshes outside the folder.
    root: OwnedFd,
    /// Where it was read from, which its pictures' thumbnails are read
    /// below, as the person's own.
    path: PathBuf,
    /// Where shortcuts' icons are found.
    icon_dirs: Vec<PathBuf>,
    /// The pictures' thumbnails its rows show.
    thumbnails: Thumbnails,
    /// What it holds, arranged as Files arranges it, each folder opened in
    /// place followed by what it holds, hidden items left out as Files
    /// leaves them.
    entries: Vec<Entry>,
    /// The folders opened in place, by their path from it.
    expanded: HashSet<OsString>,
    /// The column sorted by, and whether descending.
    sort: (Column, bool),
    /// When it last changed.
    modified: Option<SystemTime>,
    /// How much its whole tree weighs, once counted.
    size: Size,
    scroll: SmoothScroll,
    /// The row selected, by its path from the folder.
    cursor: Option<OsString>,
    /// Whether the keyboard moved last, which shows the cursor's ring.
    keyboard: bool,
    /// The last plain click on a row, for a double click.
    last_press: Option<Press>,
    /// The table's offscreen layer, kept between frames.
    layer: Option<Pixmap>,
}

/// What a click in the table does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pick {
    /// Sorts by a column.
    Sort(Column),
    /// Selects the `i`th row; twice opens or closes a folder in place.
    Row(usize),
    /// The `i`th row's disclosure chevron.
    Disclose(usize),
}

/// How much a folder's tree weighs.
#[derive(Debug)]
enum Size {
    /// Being counted.
    Counting(Counter),
    /// Counted: `partial` when something in it couldn't be.
    Known { bytes: u64, partial: bool },
    /// The count couldn't start or stopped.
    Unknown,
}

/// The thread counting a folder's size: the pipe it wakes the window
/// through, which ends with it, what it tells, and its flag to stop, set
/// once its answer is no longer wanted.
#[derive(Debug)]
struct Counter {
    wake: io::PipeReader,
    tally: Receiver<Tally>,
    stop: Arc<AtomicBool>,
}

impl Drop for Counter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// What the count found: how many items and bytes, and whether anything
/// was left out.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Tally {
    items: usize,
    bytes: u64,
    partial: bool,
}

impl FolderLook {
    /// The folder at `path`, which isn't followed when a link, its
    /// shortcuts' icons found from `home`; its size starts being counted.
    ///
    /// # Errors
    ///
    /// When it isn't a folder that can be listed.
    pub fn read(path: &Path, home: &Path) -> io::Result<Self> {
        let root = open_dir(CWD, path)?;
        let modified = fstat(&root).ok().map(|stat| stat_mtime(&stat));
        let counter_fd = open_dir(&root, ".").ok();
        let mut look = Self {
            root,
            path: path.to_owned(),
            icon_dirs: apps::default_icon_dirs(home),
            thumbnails: Thumbnails::default(),
            entries: Vec::new(),
            expanded: HashSet::new(),
            sort: (Column::Name, false),
            modified,
            size: Size::Unknown,
            scroll: SmoothScroll::default(),
            cursor: None,
            keyboard: false,
            last_press: None,
            layer: None,
        };
        look.refresh()?;
        if let Some(folder) = counter_fd {
            look.size = count_size(folder);
        }
        Ok(look)
    }

    /// Lists it again, with the folders opened in place, as sorted; a
    /// cursor no longer shown is dropped.
    fn refresh(&mut self) -> io::Result<()> {
        let (entries, expanded) = table::list_tree_fd(&self.root, &self.expanded, &self.icon_dirs)?;
        let mut entries = arrange(entries, self.sort.0, self.sort.1);
        entries.retain(|entry| !entry.hidden());
        self.entries = entries;
        self.expanded = expanded;
        if self
            .cursor
            .as_ref()
            .is_some_and(|cursor| self.position(cursor).is_none())
        {
            self.cursor = None;
        }
        Ok(())
    }

    /// The header's line under its name: how many items it holds and how
    /// much its tree weighs, "at least" that with a "+" when some of it
    /// couldn't be counted, "Computing size…" while it is, and when it
    /// changed: "14 items · 48.2 MB · Modified 3 hr ago", or "No items ·
    /// Modified 3 hr ago".
    #[must_use]
    pub fn summary(&self) -> String {
        let count = self.entries.iter().filter(|entry| entry.depth == 0).count();
        let mut parts = Vec::new();
        if count == 0 {
            parts.push("No items".to_owned());
        } else {
            parts.push(items(count));
            match &self.size {
                Size::Counting(_) => parts.push("Computing size\u{2026}".to_owned()),
                Size::Known { bytes, partial } => {
                    let more = if *partial { "+" } else { "" };
                    parts.push(format!("{}{more}", size_label(*bytes)));
                }
                Size::Unknown => {}
            }
        }
        if let Some(modified) = self.modified {
            let when = modified_label(modified, SystemTime::now(), &TimeZone::local());
            parts.push(if when == "Just now" {
                "Modified just now".to_owned()
            } else {
                format!("Modified {when}")
            });
        }
        parts.join(" \u{00B7} ")
    }

    /// Its rows, each its name and what it is, in the table's order.
    #[must_use]
    pub fn names(&self) -> Vec<(&str, &str)> {
        self.entries
            .iter()
            .map(|entry| (entry.label.as_str(), entry.type_label.as_str()))
            .collect()
    }

    /// The pipes its size's count, while it counts, and its thumbnails'
    /// worker wake the window through.
    #[must_use]
    pub fn wake_fds(&self) -> Vec<BorrowedFd<'_>> {
        let counting = match &self.size {
            Size::Counting(counter) => Some(counter.wake.as_fd()),
            Size::Known { .. } | Size::Unknown => None,
        };
        counting
            .into_iter()
            .chain(self.thumbnails.wake_fd())
            .collect()
    }

    /// Takes its size once counted and the thumbnails made since; returns
    /// whether anything changed. Never waits: until the count is done,
    /// its size doesn't change.
    pub fn on_counted(&mut self) -> bool {
        let made = self.thumbnails.take_ready();
        let Size::Counting(counter) = &self.size else {
            return made;
        };
        self.size = match counter.tally.try_recv() {
            Ok(tally) => Size::Known {
                bytes: tally.bytes,
                partial: tally.partial,
            },
            Err(TryRecvError::Empty) => return made,
            Err(TryRecvError::Disconnected) => Size::Unknown,
        };
        true
    }

    /// The table filling `area`, matching Files' layout.
    fn table(area: Rect) -> Table {
        Table::new(area)
    }

    /// The `position`th row's name.
    fn name_at(&self, position: usize) -> Option<OsString> {
        self.entries.get(position).map(|entry| entry.name.clone())
    }

    /// Where the row of `name` is.
    fn position(&self, name: &OsString) -> Option<usize> {
        self.entries.iter().position(|entry| entry.name == *name)
    }

    /// Opens the folder `name` in place, or closes it with every folder
    /// opened in it; a cursor inside goes to it.
    fn toggle(&mut self, name: &OsString) {
        if self.expanded.contains(name) {
            table::close(&mut self.expanded, name);
            if self
                .cursor
                .as_ref()
                .is_some_and(|cursor| cursor != name && table::inside(cursor, name))
            {
                self.cursor = Some(name.clone());
            }
        } else if self
            .position(name)
            .and_then(|position| self.entries.get(position))
            .is_some_and(Entry::expandable)
        {
            self.expanded.insert(name.clone());
        }
        // A folder gone since keeps the table as it was.
        let _ = self.refresh();
    }

    /// Runs `pick`, clicked at `at`.
    pub(crate) fn pick(&mut self, pick: Pick, at: (i32, i32)) {
        match pick {
            Pick::Sort(column) => {
                self.sort = table::sort_by(self.sort, column);
                let _ = self.refresh();
            }
            Pick::Disclose(position) => {
                if let Some(name) = self.name_at(position) {
                    self.toggle(&name);
                }
            }
            Pick::Row(position) => {
                let Some(name) = self.name_at(position) else {
                    return;
                };
                self.keyboard = false;
                let now = Instant::now();
                if table::double_click(self.last_press.take(), &name, at, now) {
                    self.toggle(&name);
                } else {
                    self.last_press = Some((name.clone(), at, now));
                }
                self.cursor = Some(name);
            }
        }
    }

    /// Moves the cursor for an arrow, Home, End or a page key, the right
    /// arrow opening its folder in place and the left closing it, or going
    /// to the folder it is in, in a table filling `area`; returns whether
    /// the key was taken.
    pub fn key(&mut self, area: Rect, key: u32, modifiers: u32) -> bool {
        if modifiers & (CONTROL | SHIFT) != 0 {
            return false;
        }
        match key {
            KEY_LEFT | KEY_RIGHT => self.disclose(area, key == KEY_RIGHT),
            KEY_UP | KEY_DOWN | KEY_HOME | KEY_END | KEY_PAGEUP | KEY_PAGEDOWN => {
                let table = Self::table(area);
                let current = self.cursor.as_ref().and_then(|name| self.position(name));
                let Some(target) = table::step(key, current, self.entries.len(), table.page())
                else {
                    return true;
                };
                self.cursor = self.name_at(target);
                self.reveal(&table, target);
            }
            _ => return false,
        }
        self.keyboard = true;
        true
    }

    /// The right arrow, to `open`, or the left on the cursor's row: a
    /// folder opens in place, or closes when open; on anything else, the
    /// left arrow goes to the folder it is in and scrolls it into view.
    fn disclose(&mut self, area: Rect, open: bool) {
        let Some(entry) = self
            .cursor
            .as_ref()
            .and_then(|name| self.position(name))
            .and_then(|position| self.entries.get(position))
        else {
            return;
        };
        let name = entry.name.clone();
        let parent = entry.parent().as_os_str().to_owned();
        if entry.expandable() && open != self.expanded.contains(&name) {
            self.toggle(&name);
        } else if !open && !parent.is_empty() {
            if let Some(position) = self.position(&parent) {
                self.reveal(&Self::table(area), position);
            }
            self.cursor = Some(parent);
        }
    }

    /// Glides `table` to show the `position`th row, if it doesn't.
    fn reveal(&mut self, table: &Table, position: usize) {
        let scroll = crate::shell::to_i32(self.scroll.target().round());
        if let Some(target) = table.reveal(position, scroll) {
            let max = table.max_scroll(self.entries.len());
            self.scroll
                .scroll_to(to_f32(target).clamp(0.0, max), Instant::now());
        }
    }

    /// Scrolls a table filling `area` by `delta` pixels, gliding when
    /// `smooth`; returns whether it moved.
    pub fn on_scroll(&mut self, area: Rect, delta: f32, smooth: bool) -> bool {
        if delta == 0.0 {
            return false;
        }
        let max = Self::table(area).max_scroll(self.entries.len());
        let target = (self.scroll.target() + delta).clamp(0.0, max);
        self.scroll.scroll(target, Instant::now(), smooth)
    }

    /// Keeps a table filling `area` within its length, at once, as the
    /// window changes size.
    pub fn clamp_scroll(&mut self, area: Rect) {
        self.scroll
            .clamp(Self::table(area).max_scroll(self.entries.len()));
    }

    /// Whether its scroll is still gliding.
    #[must_use]
    pub fn animating(&self) -> bool {
        self.scroll.is_active()
    }

    /// Ends its glide where it heads.
    pub fn finish_animations(&mut self) {
        self.scroll.jump_to(self.scroll.target());
    }

    /// Draws the table filling `area` of the window on `pixmap`: its
    /// header with `ui`'s, its rows on a layer of its own, `pick` making
    /// each click target's action, the selection in the accent when
    /// `active`.
    pub(crate) fn render<A: Copy + PartialEq>(
        &mut self,
        (pixmap, labels, palette): (&mut Pixmap, &mut LabelCache, Palette),
        (area, pointer, hits): Spot<'_, A>,
        active: bool,
        pick: fn(Pick) -> A,
    ) {
        let table = Self::table(area);
        let rows = self.entries.len();
        self.scroll.clamp(table.max_scroll(rows));
        self.scroll.advance(Instant::now());
        let scroll = self.scroll.offset();
        {
            let window = Rect::new_clamped(0, 0, area.right(), area.bottom());
            let mut ui = Ui::new(pixmap, labels, palette, (0, 0), window, pointer, hits);
            table.draw_header(&mut ui, self.sort, |column| pick(Pick::Sort(column)));
        }
        let list = table.list();
        let mut layer = self.layer.take();
        table::draw_list(
            &mut layer,
            (pixmap, labels, palette),
            (list, pointer, hits),
            |ui| {
                if self.entries.is_empty() {
                    let words = ("This folder is empty", "Open it in Files to add to it.");
                    ui.empty_state((list.width(), list.height()), Glyph::Folder, words);
                    return;
                }
                let now = SystemTime::now();
                self.thumbnails.begin_pass();
                for position in table.visible(scroll, rows) {
                    let Some(entry) = self.entries.get(position) else {
                        continue;
                    };
                    let selected = self.cursor.as_ref() == Some(&entry.name);
                    let look = RowLook {
                        position,
                        scroll,
                        action: pick(Pick::Row(position)),
                        disclose: entry.expandable().then(|| {
                            let open = self.expanded.contains(&entry.name);
                            (open, pick(Pick::Disclose(position)))
                        }),
                        selected: selected.then_some(Selected {
                            above: false,
                            below: false,
                            active,
                        }),
                        cut: false,
                        ring: selected && self.keyboard,
                        named: true,
                    };
                    let thumb = table::thumb(&self.thumbnails, &self.path, entry, ui.scale());
                    table.draw_row(ui, (entry, thumb.as_ref()), &look, now);
                }
                self.thumbnails.end_pass();
            },
        );
        self.layer = layer;
        let window = Rect::new_clamped(0, 0, area.right(), area.bottom());
        let mut ui = Ui::new(pixmap, labels, palette, (0, 0), window, pointer, hits);
        ui.scrollbar(list, scroll, Table::content_height(rows));
    }
}

/// Starts counting the size of the tree of `folder` on a thread of its
/// own.
fn count_size(folder: OwnedFd) -> Size {
    let started = io::pipe().and_then(|(wake, writer)| {
        let (send, tally) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("folder-size".to_owned())
            .spawn(move || {
                let mut counted = Tally::default();
                walk(&folder, 0, &mut counted, &stopped);
                send.send(counted).ok();
                // The pipe ending wakes the window to take that.
                drop(writer);
            })?;
        Ok(Counter { wake, tally, stop })
    });
    started.map_or(Size::Unknown, Size::Counting)
}

/// Adds what the folder open as `dir`, at `depth` below the one counted,
/// holds at every depth to `tally`, until [`MAX_COUNTED`] items are
/// counted or `stop` is set: depth first, each folder's own items counted
/// and its listing closed before the folders in it are opened, so only
/// the folders on the way down are open, never more than [`MAX_DEPTH`],
/// and only their folders' names are kept. Nothing is reached through a
/// link. What can't be listed, read or opened leaves the tally partial;
/// what went away as it was read is simply not there.
fn walk(dir: &OwnedFd, depth: usize, tally: &mut Tally, stop: &AtomicBool) {
    let Ok(entries) = Dir::read_from(dir) else {
        tally.partial = true;
        return;
    };
    let mut inner = Vec::new();
    for entry in entries {
        if stop.load(Ordering::Relaxed) || tally.items >= MAX_COUNTED {
            tally.partial = true;
            return;
        }
        let Ok(entry) = entry else {
            tally.partial = true;
            break;
        };
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let stat = match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => continue,
            Err(_) => {
                tally.partial = true;
                continue;
            }
        };
        tally.items += 1;
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => {
                let size = u64::try_from(stat.st_size).unwrap_or(0);
                tally.bytes = tally.bytes.saturating_add(size);
            }
            FileType::Directory => inner.push(name.to_owned()),
            _ => {}
        }
    }
    for name in inner {
        if stop.load(Ordering::Relaxed) || depth + 1 >= MAX_DEPTH {
            tally.partial = true;
            return;
        }
        match open_dir(dir, name.as_c_str()) {
            Ok(folder) => walk(&folder, depth + 1, tally, stop),
            Err(_) => tally.partial = true,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::process::geteuid;

    use super::*;

    /// A fresh folder, deleted when dropped.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("hotseat-look-folder-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("dir");
            Self(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Waits for `look`'s size to be counted, as the window does: woken
    /// through its pipe.
    fn counted(look: &mut FolderLook) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while matches!(look.size, Size::Counting(_)) {
            assert!(Instant::now() < deadline, "the count ends");
            let timeout = Timespec {
                tv_sec: 1,
                tv_nsec: 0,
            };
            {
                let wakes = look.wake_fds();
                let mut fds: Vec<PollFd<'_>> = wakes
                    .iter()
                    .map(|fd| PollFd::new(fd, PollFlags::IN))
                    .collect();
                poll(&mut fds, Some(&timeout)).expect("polls");
            }
            look.on_counted();
        }
    }

    /// What `look` says of how much it holds, before when it changed.
    fn held(look: &FolderLook) -> String {
        let summary = look.summary();
        summary
            .split(" \u{00B7} Modified")
            .next()
            .unwrap_or_default()
            .to_owned()
    }

    #[test]
    fn a_folder_counts_its_items_and_sums_its_tree_without_following_links() {
        let folder = Folder::new("sums");
        std::fs::write(folder.0.join("b.txt"), [0; 1000]).expect("writes");
        std::fs::write(folder.0.join("a10.txt"), [0; 24]).expect("writes");
        std::fs::write(folder.0.join("a9.txt"), [0; 24]).expect("writes");
        std::fs::write(folder.0.join(".hidden"), [0; 0]).expect("writes");
        std::fs::create_dir_all(folder.0.join("Zeta/deep")).expect("dir");
        std::fs::write(folder.0.join("Zeta/deep/c.bin"), [0; 952]).expect("writes");
        let outside = Folder::new("outside");
        std::fs::write(outside.0.join("big"), vec![0; 50_000]).expect("writes");
        std::os::unix::fs::symlink(&outside.0, folder.0.join("Alpha")).expect("links");
        let mut look = FolderLook::read(&folder.0, &folder.0).expect("reads");
        assert_eq!(
            look.names(),
            [
                ("Alpha", "Folder"),
                ("Zeta", "Folder"),
                ("a9.txt", "TXT document"),
                ("a10.txt", "TXT document"),
                ("b.txt", "TXT document"),
            ],
            "as Files lists it: a link to a folder as one, folders first, hidden items left out"
        );
        counted(&mut look);
        assert_eq!(
            held(&look),
            format!("5 items \u{00B7} {}", size_label(2000)),
            "nothing behind the link is counted"
        );
        assert!(look.summary().ends_with("Modified just now"));
        assert!(
            FolderLook::read(&folder.0.join("Alpha"), &folder.0).is_err(),
            "a link isn't opened"
        );
    }

    #[test]
    fn its_folders_open_in_place_sort_and_are_walked_with_the_arrow_keys() {
        let folder = Folder::new("tree");
        std::fs::create_dir_all(folder.0.join("Brand/Old")).expect("dir");
        std::fs::write(folder.0.join("Brand/logo.svg"), [0; 30]).expect("writes");
        std::fs::write(folder.0.join("big.bin"), [0; 90]).expect("writes");
        std::fs::write(folder.0.join("a.txt"), [0; 10]).expect("writes");
        let mut look = FolderLook::read(&folder.0, &folder.0).expect("reads");
        let area = Rect::new_clamped(0, 52, 760, 488);
        let names = |look: &FolderLook| -> Vec<String> {
            look.names()
                .into_iter()
                .map(|(name, _)| name.to_owned())
                .collect()
        };
        assert_eq!(names(&look), ["Brand", "a.txt", "big.bin"]);
        // Down to Brand, then Right opens it in place.
        assert!(look.key(area, KEY_DOWN, 0));
        assert!(look.key(area, KEY_RIGHT, 0));
        assert_eq!(
            names(&look),
            ["Brand", "Old", "logo.svg", "a.txt", "big.bin"]
        );
        // Into Old, opened too, then Left goes back up to Brand and closes
        // it with all opened in it.
        assert!(look.key(area, KEY_DOWN, 0));
        assert!(look.key(area, KEY_RIGHT, 0));
        assert!(look.key(area, KEY_LEFT, 0));
        assert!(look.key(area, KEY_LEFT, 0));
        assert_eq!(
            look.cursor.as_deref(),
            Some(OsString::from("Brand").as_os_str())
        );
        assert!(look.key(area, KEY_LEFT, 0));
        assert_eq!(names(&look), ["Brand", "a.txt", "big.bin"]);
        assert!(look.expanded.is_empty(), "closing Brand closes Old in it");
        // A double click on a folder's row opens it, and the chevron closes
        // it again.
        look.pick(Pick::Row(0), (10, 10));
        look.pick(Pick::Row(0), (10, 10));
        assert_eq!(
            names(&look),
            ["Brand", "Old", "logo.svg", "a.txt", "big.bin"]
        );
        look.pick(Pick::Disclose(0), (10, 10));
        assert_eq!(names(&look), ["Brand", "a.txt", "big.bin"]);
        // Size sorts largest first, folders still first.
        look.pick(Pick::Sort(Column::Size), (10, 10));
        assert_eq!(names(&look), ["Brand", "big.bin", "a.txt"]);
        assert!(!look.key(area, KEY_UP, CONTROL), "Ctrl+arrows aren't its");
    }

    #[test]
    fn its_scroll_stays_within_its_rows_as_the_window_changes() {
        let folder = Folder::new("scroll");
        for index in 0..40 {
            std::fs::write(folder.0.join(format!("{index:02}.txt")), [0; 1]).expect("writes");
        }
        let mut look = FolderLook::read(&folder.0, &folder.0).expect("reads");
        let small = Rect::new_clamped(0, 52, 760, 300);
        assert!(look.on_scroll(small, 10_000.0, false));
        let max = FolderLook::table(small).max_scroll(40);
        assert!((look.scroll.target() - max).abs() < f32::EPSILON);
        let tall = Rect::new_clamped(0, 52, 760, 2000);
        look.clamp_scroll(tall);
        assert!(look.scroll.target().abs() < f32::EPSILON, "all rows fit");
    }

    #[test]
    fn a_tree_deeper_than_the_folders_it_may_hold_open_is_counted_in_part() {
        let folder = Folder::new("deep");
        let mut deepest = folder.0.clone();
        for _ in 0..=MAX_DEPTH {
            deepest.push("d");
        }
        std::fs::create_dir_all(&deepest).expect("dirs");
        std::fs::write(folder.0.join("d/top.bin"), [0; 10]).expect("writes");
        std::fs::write(deepest.join("bottom.bin"), [0; 10]).expect("writes");
        let mut look = FolderLook::read(&folder.0, &folder.0).expect("reads");
        counted(&mut look);
        assert_eq!(
            held(&look),
            format!("1 item \u{00B7} {}+", size_label(10)),
            "what lies past the deepest folder opened is left out, and said so"
        );
    }

    #[test]
    fn a_folder_that_cant_be_listed_leaves_the_size_partial() {
        use std::os::unix::fs::PermissionsExt;
        if geteuid().is_root() {
            // Root lists any folder; nothing is left out.
            return;
        }
        let folder = Folder::new("locked");
        std::fs::create_dir_all(folder.0.join("Locked")).expect("dir");
        std::fs::write(folder.0.join("a.bin"), [0; 10]).expect("writes");
        let locked = folder.0.join("Locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("locks");
        let mut look = FolderLook::read(&folder.0, &folder.0).expect("reads");
        counted(&mut look);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("opens");
        assert_eq!(held(&look), format!("2 items \u{00B7} {}+", size_label(10)));
    }

    #[test]
    fn an_empty_folder_says_so_and_when_it_changed() {
        let folder = Folder::new("empty");
        let mut look = FolderLook::read(&folder.0, &folder.0).expect("reads");
        counted(&mut look);
        assert_eq!(look.summary(), "No items \u{00B7} Modified just now");
    }

    #[test]
    fn a_swapped_root_or_subfolder_link_is_never_followed_on_refresh() {
        use std::os::unix::fs::symlink;
        let outside = Folder::new("swap-outside");
        std::fs::write(outside.0.join("secret.txt"), b"nope").expect("writes");
        let holder = Folder::new("swap-holder");
        let target = holder.0.join("Shown");
        std::fs::create_dir_all(target.join("Sub")).expect("dirs");
        std::fs::write(target.join("Sub/safe.txt"), b"ok").expect("writes");

        let mut look = FolderLook::read(&target, &holder.0).expect("reads");
        look.pick(Pick::Disclose(0), (0, 0));
        assert!(look.entries.iter().any(|entry| entry.label == "safe.txt"));

        // Swap the expanded subfolder with a symlink to `outside`.
        std::fs::remove_dir_all(target.join("Sub")).expect("removes sub");
        symlink(&outside.0, target.join("Sub")).expect("links sub");
        look.refresh().expect("refreshes");
        assert!(
            !look.entries.iter().any(|entry| entry.label == "secret.txt"),
            "swapped subfolder symlink must not be followed"
        );

        // Swap the root folder itself with a symlink to `outside`.
        let parked = holder.0.join("Parked");
        std::fs::rename(&target, &parked).expect("moves root");
        symlink(&outside.0, &target).expect("links root");
        look.refresh().expect("refreshes pinned root");
        look.pick(Pick::Sort(Column::Size), (0, 0));
        assert!(
            look.entries.iter().any(|entry| entry.label == "Sub"),
            "pinned root still lists its original entries"
        );
        assert!(
            !look.entries.iter().any(|entry| entry.label == "secret.txt"),
            "pinned root descriptor must not follow swapped root symlink"
        );
    }

    #[test]
    fn left_arrow_from_a_nested_row_scrolls_its_parent_back_into_view() {
        let folder = Folder::new("reveal-parent");
        std::fs::create_dir_all(folder.0.join("Sub")).expect("dir");
        for index in 0..25 {
            std::fs::write(folder.0.join(format!("Sub/{index:02}.txt")), [0; 1]).expect("writes");
        }
        let mut look = FolderLook::read(&folder.0, &folder.0).expect("reads");
        let area = Rect::new_clamped(0, 52, 760, 220);
        // Select Sub, expand it, and jump to the last nested row so Sub scrolls off the top.
        assert!(look.key(area, KEY_DOWN, 0));
        assert!(look.key(area, KEY_RIGHT, 0));
        assert!(look.key(area, KEY_END, 0));
        assert!(look.scroll.target() > 0.0, "scrolled past parent");

        // Pressing Left moves cursor back to Sub and scrolls Sub into view.
        assert!(look.key(area, KEY_LEFT, 0));
        assert_eq!(look.cursor.as_deref(), Some(std::ffi::OsStr::new("Sub")));
        assert!(
            look.scroll.target() <= f32::EPSILON,
            "parent row should be scrolled back into view: {}",
            look.scroll.target()
        );
    }
}
