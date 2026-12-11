//! Files' window: places in a sidebar on the window's glass, the Trash
//! last, and on the content sheet a toolbar, the folder's sortable list
//! under a pinned header, and a status bar, drawn in the desktop's own
//! theme. Rows drag onto folders, places and breadcrumbs, and `Ctrl+Z`
//! takes back the last moves, renames and moves to the Trash.

#[cfg(test)]
mod tests;

use std::collections::{HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::BorrowedFd;
use std::path::{Component, Path, PathBuf};
use std::time::{Instant, SystemTime};

use tiny_skia::{Color, ColorU8, Pixmap, Transform};

use super::{
    Column, Entry, Properties, UNKNOWN_SIZE, UNTITLED, copy_into, items, label, list, list_trash,
    modified_label, move_into, move_into_as, new_folder, new_text_file, remove, rename, size_label,
    sort,
};
use crate::apps;
use crate::damage::Rect;
use crate::file_uri::TOO_MANY;
use crate::files::open_home_folder;
use crate::shell::{ShellStyle, to_f32, to_i32};
use crate::shell_ipc::{FileHandler, ShellClient, ShellInfo, ShellRequest};
use crate::trash;
use crate::ui::draw::{self, BODY, CAPTION, CAPTION_STRONG, LabelCache, STRONG, with_alpha};
use crate::ui::icons::{Direction, Glyph};
use crate::ui::motion::{FAST, SmoothScroll, Tween};
use crate::ui::open_with::{self, Choice, OpenWith, SubmenuAim};
use crate::ui::pane;
use crate::ui::text_field::TextField;
use crate::ui::tokens::{
    CARD_RADIUS, CONTROL_RADIUS, DOUBLE_CLICK, DOUBLE_CLICK_SLOP, MENU_RISE, PILL_RADIUS,
};
use crate::ui::widgets::{
    Dwell, MenuEntry, MenuItem, PropertiesLayout, Ui, draw_marquee, menu_heights, menu_row_rect,
    menu_step, properties_layout,
};
use crate::ui::window::{AppView, Copied, DropAction, PointerEvent, Request};
use crate::watch::DirWatch;
use crate::wayland::keys::{
    ALT, CONTROL, KEY_A, KEY_BACKSPACE, KEY_C, KEY_DELETE, KEY_DOWN, KEY_END, KEY_ENTER, KEY_ESC,
    KEY_F, KEY_F2, KEY_F5, KEY_H, KEY_HOME, KEY_KPENTER, KEY_L, KEY_LEFT, KEY_N, KEY_PAGEDOWN,
    KEY_PAGEUP, KEY_R, KEY_RIGHT, KEY_SPACE, KEY_TAB, KEY_UP, KEY_V, KEY_X, KEY_Z, SHIFT,
};

/// The toolbar's height, its hairline on the last row, and its buttons'
/// inset from the sheet's edges, which puts the Back glyph's center on
/// the rows' icon axis.
const TOOLBAR_HEIGHT: i32 = 48;
const TOOLBAR_PADDING: i32 = 14;
const TOOL_BUTTON: i32 = 28;
const TOOL_GAP: i32 = 4;
const TOOL_TOP: i32 = 10;
/// The band a notice takes under the toolbar: 8, its 34, and 8.
const NOTICE_BAND: i32 = 50;
const NOTICE_HEIGHT: i32 = 34;
/// The column header's height, its hairline on the last row, and the
/// status bar's, its hairline on the first.
const HEADER_HEIGHT: i32 = 32;
const STATUS_HEIGHT: i32 = 28;
/// The rows' inset from the sheet's sides, their text's padding inside
/// them, and the list's padding above the first and below the last.
const LIST_INSET: i32 = 8;
const CELL_PADDING: i32 = 12;
const LIST_PADDING: i32 = 4;
/// A row, its icon and the gap after it, and the gap after a column.
const ROW: i32 = 36;
const ICON: i32 = 16;
const ICON_GAP: i32 = 8;
const GUTTER: i32 = 12;
/// The fixed columns' widths, and the least the name keeps.
const MODIFIED_WIDTH: i32 = 132;
const TYPE_WIDTH: i32 = 112;
const SIZE_WIDTH: i32 = 88;
const NAME_MIN: i32 = 180;
/// The fixed columns shown, the first set that leaves the name enough.
const COLUMN_SETS: [&[Column]; 3] = [
    &[Column::Modified, Column::Type, Column::Size],
    &[Column::Modified, Column::Size],
    &[Column::Size],
];
/// The inline rename field's height.
const FIELD_HEIGHT: i32 = 26;
/// The search field's widest and narrowest, and the room the rest of the
/// toolbar keeps.
const SEARCH_WIDTH: (i32, i32) = (120, 200);
const SEARCH_ROOM: i32 = 440;
/// A breadcrumb's padding on each side, its height, and the slot of the
/// chevron between two.
const CRUMB_PADDING: i32 = 6;
const CRUMB_HEIGHT: i32 = 24;
const CRUMB_SEPARATOR: i32 = 16;
/// A selected row's accent tint.
const SELECTED_ALPHA: u8 = 34;
/// An empty folder's group: its chip, and its height, lifted a little
/// above center to look centered.
const EMPTY_CHIP: i32 = 40;
const EMPTY_GROUP: i32 = 88;
const EMPTY_LIFT: i32 = 8;
/// How far a press on a row moves before it drags.
const DRAG_THRESHOLD: i32 = 4;
/// How far under the pointer the pill naming dragged files hangs.
const GHOST_DROP: i32 = 16;
/// The most changes `Ctrl+Z` takes back.
const UNDO_DEPTH: usize = 20;

/// A place in the sidebar, in its order: the Trash alone after a divider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Home,
    Desktop,
    Downloads,
    Files,
    Trash,
}

impl Place {
    const ALL: [Self; 5] = [
        Self::Home,
        Self::Desktop,
        Self::Downloads,
        Self::Files,
        Self::Trash,
    ];
    /// How many come before the divider.
    const FOLDERS: usize = 4;

    const fn name(self) -> &'static str {
        match self {
            Self::Home => "Home",
            Self::Desktop => "Desktop",
            Self::Downloads => "Downloads",
            Self::Files => "Files",
            Self::Trash => "Trash",
        }
    }

    const fn glyph(self) -> Glyph {
        match self {
            Self::Home => Glyph::Home,
            Self::Desktop => Glyph::Desktop,
            Self::Downloads => Glyph::Download,
            Self::Files => Glyph::Folder,
            Self::Trash => Glyph::Trash,
        }
    }
}

/// Where dragged rows go.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    Folder(PathBuf),
    Trash,
}

/// A press on selected rows, which drags them once it moves far enough,
/// and on out of the window once it leaves it.
#[derive(Debug)]
struct Drag {
    from: (i32, i32),
    paths: Vec<PathBuf>,
    moving: bool,
    /// The row a press on one of several selected rows selects alone, when
    /// it ends without dragging.
    collapse: Option<OsString>,
}

/// What the clipboard holds, as far as Files shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Clipboard {
    /// No files: nothing to paste here.
    NoFiles,
    /// Files another window or app put there.
    Files,
    /// Files this window cut (`true`) or copied, while they are still
    /// there: cut rows fade.
    Own { cut: bool, paths: Vec<PathBuf> },
}

impl Clipboard {
    /// Whether Paste has files to paste.
    const fn has_files(&self) -> bool {
        !matches!(self, Self::NoFiles)
    }

    /// Whether `path` is cut from this window.
    fn is_cut(&self, path: &Path) -> bool {
        matches!(self, Self::Own { cut: true, paths } if paths.iter().any(|cut| cut == path))
    }
}

/// A press on the list around the rows, dragged into a marquee that
/// selects the rows it crosses.
#[derive(Debug)]
struct Marquee {
    /// Where it started and where the pointer is, on the list's content:
    /// the rows' coordinates, which scroll with them.
    from: (i32, i32),
    to: (i32, i32),
    /// The selection it adds to: what Ctrl kept, else nothing.
    base: HashSet<OsString>,
}

impl Marquee {
    /// Its rectangle on the list's content, at least a pixel each way.
    fn rect(&self) -> Rect {
        let (x, y) = (self.from.0.min(self.to.0), self.from.1.min(self.to.1));
        let width = (self.from.0 - self.to.0).abs() + 1;
        let height = (self.from.1 - self.to.1).abs() + 1;
        Rect::new_clamped(x, y, width, height)
    }
}

/// A file's on-disk identity (`(st_dev, st_ino)`), so `Ctrl+Z` never acts on
/// a different file that later took the same path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileId(u64, u64);

fn file_id(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some(FileId(meta.dev(), meta.ino()))
}

fn same_file(path: &Path, expected: Option<FileId>) -> bool {
    expected.is_none_or(|id| file_id(path) == Some(id))
}

/// Replaces a matching `old` path prefix on `path` with `new`.
fn replace_prefix(path: &mut PathBuf, old: &Path, new: &Path) -> bool {
    let Ok(rest) = path.strip_prefix(old) else {
        return false;
    };
    *path = if rest.as_os_str().is_empty() {
        new.to_path_buf()
    } else {
        new.join(rest)
    };
    true
}

/// Updates earlier undo entries when an undo restores a moved or trashed item
/// under a numbered name (`new` instead of `old`) or with a new on-disk
/// identity (`new_id` instead of `old_id`, as after a cross-filesystem copy),
/// so subsequent `Ctrl+Z` steps keep tracking the restored item.
fn retarget_undo(
    undo: &mut [Undo],
    old_id: Option<FileId>,
    old: &Path,
    new: &Path,
    new_id: Option<FileId>,
) {
    let copied = old_id.is_some() && new_id != old_id;
    for entry in undo.iter_mut().rev() {
        match entry {
            Undo::Rename(from, to, entry_id) => {
                if *to == old {
                    if old_id.is_none() || *entry_id == old_id {
                        *to = new.to_path_buf();
                        *entry_id = new_id;
                        return;
                    }
                } else {
                    replace_prefix(from, old, new);
                    if replace_prefix(to, old, new) && copied {
                        *entry_id = file_id(to);
                    }
                }
            }
            Undo::Move(moves) => {
                for move_entry in moves {
                    if move_entry.to == old {
                        if old_id.is_none() || move_entry.after_id == old_id {
                            move_entry.to = new.to_path_buf();
                            move_entry.after_id = new_id;
                            return;
                        }
                    } else {
                        replace_prefix(&mut move_entry.from, old, new);
                        if replace_prefix(&mut move_entry.to, old, new) && copied {
                            move_entry.after_id = file_id(&move_entry.to);
                        }
                    }
                }
            }
            Undo::Trash(_) => {}
        }
    }
}

/// One moved item tracked by `Ctrl+Z`, with its identity before and after the
/// move so cross-filesystem copies still match earlier undo steps.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MovedItem {
    from: PathBuf,
    to: PathBuf,
    before_id: Option<FileId>,
    after_id: Option<FileId>,
}

/// One trashed item tracked by `Ctrl+Z`, with its original identity and its
/// identity inside the Trash.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TrashedItem {
    name: OsString,
    original: PathBuf,
    before_id: Option<FileId>,
    trash_id: Option<FileId>,
}

/// A change `Ctrl+Z` takes back.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Undo {
    Move(Vec<MovedItem>),
    Rename(PathBuf, PathBuf, Option<FileId>),
    Trash(Vec<TrashedItem>),
}

/// Where the keys go when no menu, confirmation or rename takes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    List,
    Search,
}

/// What a click does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Place(Place),
    Back,
    Forward,
    Up,
    Crumb(usize),
    /// The breadcrumbs' room, which turns into the path field.
    PathBar,
    PathField,
    SearchField,
    ClearSearch,
    NewFolder,
    ToggleHidden,
    EmptyTrash,
    Sort(Column),
    /// The `i`th row shown.
    Row(usize),
    Background,
    RenameField,
    DismissNotice,
    CloseProperties,
    /// The menu's `i`th line.
    Menu(usize),
    /// The `Open with` submenu's `i`th line.
    Submenu(usize),
}

/// What a menu's item does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Item {
    Open,
    OpenWith,
    Download,
    Cut,
    Copy,
    Paste,
    CopyPath,
    Rename,
    MoveToTrash,
    Restore,
    DeletePermanently,
    EmptyTrash,
    NewFolder,
    NewTextFile,
    OpenInTerminal,
    Properties,
    ToggleHidden,
    Refresh,
    OpenTrash,
    ConfirmEmptyTrash,
    Cancel,
}

impl Item {
    const fn label(self) -> &'static str {
        match self {
            Self::Open | Self::OpenTrash => "Open",
            Self::OpenWith => open_with::OPEN_WITH,
            Self::Download => "Download to computer",
            Self::Cut => "Cut",
            Self::Copy => "Copy",
            Self::Paste => "Paste",
            Self::CopyPath => "Copy path",
            Self::Rename => "Rename",
            Self::MoveToTrash => "Move to Trash",
            Self::Restore => "Restore",
            Self::DeletePermanently => "Delete Permanently",
            Self::EmptyTrash | Self::ConfirmEmptyTrash => "Empty Trash",
            Self::NewFolder => "New folder",
            Self::NewTextFile => "New text file",
            Self::OpenInTerminal => "Open in Terminal",
            Self::Properties => "Properties",
            Self::ToggleHidden => "Show hidden files",
            Self::Refresh => "Refresh",
            Self::Cancel => "Cancel",
        }
    }

    const fn shortcut(self) -> Option<&'static str> {
        match self {
            Self::Open | Self::ConfirmEmptyTrash => Some("Enter"),
            Self::Download
            | Self::OpenTrash
            | Self::OpenWith
            | Self::Restore
            | Self::EmptyTrash
            | Self::NewTextFile
            | Self::OpenInTerminal => None,
            Self::Properties => Some("Alt+Enter"),
            Self::Cut => Some("Ctrl+X"),
            Self::Copy => Some("Ctrl+C"),
            Self::Paste => Some("Ctrl+V"),
            Self::CopyPath => Some("Ctrl+Shift+C"),
            Self::Rename => Some("F2"),
            Self::MoveToTrash | Self::DeletePermanently => Some("Del"),
            Self::NewFolder => Some("Ctrl+Shift+N"),
            Self::ToggleHidden => Some("Ctrl+H"),
            Self::Refresh => Some("F5"),
            Self::Cancel => Some("Esc"),
        }
    }

    const fn danger(self) -> bool {
        matches!(
            self,
            Self::DeletePermanently | Self::EmptyTrash | Self::ConfirmEmptyTrash
        )
    }
}

/// A menu's line.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Line {
    Item(Item),
    Caption(String),
    Divider,
}

/// An open context menu, or emptying the Trash's confirmation.
#[derive(Debug, Clone)]
struct Menu {
    /// Where it was opened, in window coordinates.
    at: (i32, i32),
    lines: Vec<Line>,
    highlight: Option<usize>,
    /// The row it was opened on.
    target: Option<OsString>,
    /// The submenu of the apps that open the file it is on, if any.
    open_with: Option<OpenWith>,
    /// Its card and its submenu's, once drawn.
    card: Option<Rect>,
    submenu: Option<Rect>,
}

impl Menu {
    fn new(at: (i32, i32), groups: Vec<Vec<Line>>, target: Option<OsString>) -> Self {
        // A divider only between groups that have something.
        let mut lines = Vec::new();
        for group in groups.into_iter().filter(|group| !group.is_empty()) {
            if !lines.is_empty() {
                lines.push(Line::Divider);
            }
            lines.extend(group);
        }
        Self {
            at,
            lines,
            highlight: None,
            target,
            open_with: None,
            card: None,
            submenu: None,
        }
    }

    /// The lines that are items, by index.
    fn items(&self) -> impl Iterator<Item = usize> {
        self.lines
            .iter()
            .enumerate()
            .filter(|(_, line)| matches!(line, Line::Item(_)))
            .map(|(index, _)| index)
    }

    /// Whether line `index` is `Open with`.
    fn is_open_with(&self, index: usize) -> bool {
        self.lines.get(index) == Some(&Line::Item(Item::OpenWith))
    }

    /// Whether `x`, `y` is on its card or its submenu's.
    fn contains(&self, x: i32, y: i32) -> bool {
        [self.card, self.submenu]
            .into_iter()
            .flatten()
            .any(|card| card.contains(x, y))
    }

    /// What the pointer at `x`, `y` is on, `action`, as the menu takes it:
    /// on the submenu's card only its own items, never a line of the menu
    /// drawn beneath, so its caption, divider and padding are part of it.
    fn on(&self, (x, y): (i32, i32), action: Option<Action>) -> Option<Action> {
        if self.submenu.is_some_and(|submenu| submenu.contains(x, y)) {
            action.filter(|action| matches!(action, Action::Submenu(_)))
        } else {
            action
        }
    }

    /// Lights what the pointer is on, `action`: an item of the menu, which
    /// opens the submenu when it is `Open with` and shuts it otherwise, or
    /// one of the submenu's; off them, what is lit stays. Returns whether
    /// that changed anything.
    fn hover(&mut self, action: Option<Action>) -> bool {
        match action {
            Some(Action::Submenu(index)) => self
                .open_with
                .as_mut()
                .is_some_and(|open_with| open_with.hover(index)),
            Some(Action::Menu(index)) if matches!(self.lines.get(index), Some(Line::Item(_))) => {
                let on_open_with = self.is_open_with(index);
                let before = (self.highlight, self.open_with.clone());
                self.highlight = Some(index);
                if let Some(open_with) = &mut self.open_with {
                    if on_open_with {
                        open_with.open(false);
                    } else {
                        open_with.close();
                    }
                }
                before != (self.highlight, self.open_with.clone())
            }
            _ => false,
        }
    }
}

/// A rename in progress: the item's name, and the field taking the new
/// one.
#[derive(Debug)]
struct Rename {
    name: OsString,
    field: TextField,
}

/// Where a window of one size has its parts, in window coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Layout {
    sheet: Rect,
    back: Rect,
    forward: Rect,
    up: Rect,
    new_folder: Rect,
    hidden: Rect,
    search: Rect,
    /// The breadcrumbs' room, from its left to its right.
    crumbs: (i32, i32),
    /// The column header's top.
    header: i32,
    /// The scrolling list.
    list: Rect,
    /// The rows' text: from its left, and its width.
    content: (i32, i32),
    /// The columns shown, each with its left and width, Name first.
    columns: Vec<(Column, i32, i32)>,
}

impl Layout {
    fn new(size: (i32, i32), notice: bool) -> Self {
        let sheet = pane::sheet(size, true);
        let (sx, sw) = (sheet.x(), sheet.width());
        let tool = |x| Rect::new_clamped(x, TOOL_TOP, TOOL_BUTTON, TOOL_BUTTON);
        let pitch = TOOL_BUTTON + TOOL_GAP;
        let back = tool(sx + TOOLBAR_PADDING);
        let search_width = (sw - SEARCH_ROOM).clamp(SEARCH_WIDTH.0, SEARCH_WIDTH.1);
        let search = Rect::new_clamped(
            sx + sw - TOOLBAR_PADDING - search_width,
            TOOL_TOP,
            search_width,
            TOOL_BUTTON,
        );
        let hidden = tool(search.x() - 8 - TOOL_BUTTON);
        let new_folder = tool(hidden.x() - pitch);
        let up = tool(back.x() + 2 * pitch);
        let header = TOOLBAR_HEIGHT + if notice { NOTICE_BAND } else { 0 };
        let list_top = header + HEADER_HEIGHT;
        let content = (sx + 20, sw - 40);
        let widths = |set: &[Column]| set.iter().map(|&column| width(column)).sum::<i32>();
        let set = COLUMN_SETS
            .into_iter()
            .find(|set| content.1 - widths(set) >= NAME_MIN)
            .unwrap_or(COLUMN_SETS[2]);
        let mut columns = vec![(Column::Name, content.0, content.1 - widths(set))];
        let mut x = content.0 + content.1 - widths(set);
        for &column in set {
            columns.push((column, x, width(column)));
            x += width(column);
        }
        Self {
            sheet,
            back,
            forward: tool(back.x() + pitch),
            up,
            new_folder,
            hidden,
            search,
            crumbs: (up.right() + GUTTER, new_folder.x() - GUTTER),
            header,
            list: Rect::new_clamped(sx, list_top, sw, size.1 - STATUS_HEIGHT - list_top),
            content,
            columns,
        }
    }

    /// The Name column's width.
    fn name_width(&self) -> i32 {
        self.columns.first().map_or(0, |&(_, _, width)| width)
    }

    /// A row's rectangle on the list's layer, scrolled by `scroll`.
    fn row(&self, index: usize, scroll: i32) -> Rect {
        let index = i32::try_from(index).unwrap_or(i32::MAX);
        Rect::new_clamped(
            LIST_INSET,
            LIST_PADDING.saturating_add(index.saturating_mul(ROW)) - scroll,
            self.list.width() - 2 * LIST_INSET,
            ROW,
        )
    }
}

/// A fixed column's width.
const fn width(column: Column) -> i32 {
    match column {
        Column::Name => 0,
        Column::Modified => MODIFIED_WIDTH,
        Column::Type => TYPE_WIDTH,
        Column::Size => SIZE_WIDTH,
    }
}

/// Files' state and drawing.
#[derive(Debug)]
pub struct FilesView {
    info: ShellInfo,
    style: ShellStyle,
    client: Option<ShellClient>,
    home: PathBuf,
    /// Where shortcuts' icons are found.
    icon_dirs: Vec<PathBuf>,
    dir: PathBuf,
    /// `dir` watched, to show what changes in it at once, wherever it is
    /// changed.
    watch: DirWatch,
    back: Vec<PathBuf>,
    forward: Vec<PathBuf>,
    /// What `dir` holds, sorted.
    entries: Vec<Entry>,
    /// The entries shown, by index, after hidden files and the search.
    shown: Vec<usize>,
    /// The column sorted by, and whether descending.
    sort: (Column, bool),
    show_hidden: bool,
    search: TextField,
    /// Names in `dir`, always among those shown.
    selected: HashSet<OsString>,
    anchor: Option<OsString>,
    cursor: Option<OsString>,
    clipboard: Clipboard,
    rename: Option<Rename>,
    menu: Option<Menu>,
    /// The path typed in place of the breadcrumbs, while it is.
    path: Option<TextField>,
    /// The Properties card showing, over everything until dismissed.
    properties: Option<Properties>,
    notice: Option<String>,
    focus: Focus,
    /// Whether the keyboard moved last, which shows the cursor's ring.
    keyboard: bool,
    /// Whether the window has the keyboard focus.
    focused: bool,
    pointer: Option<(i32, i32)>,
    hits: Vec<(Rect, Action)>,
    /// The button the pointer went down on, which acts if it comes up
    /// there.
    pressed: Option<Action>,
    scroll: SmoothScroll,
    size: (i32, i32),
    /// The last plain press on a row, where and when, for a double click.
    last_press: Option<(OsString, (i32, i32), Instant)>,
    /// The menu as last drawn, kept to fade out once it closes, and how
    /// shown the menu is, from 0 to 1.
    drawn_menu: Option<Menu>,
    menu_shown: Tween,
    /// When the frame being drawn is: [`View::animating`] asks of the
    /// same moment, so the frame a fade settles on is drawn.
    now: Instant,
    /// The pointer on its way to the open `Open with` submenu.
    aim: SubmenuAim,
    /// The list's offscreen layer, kept between frames.
    layer: Option<Pixmap>,
    /// The menu's offscreen layer, kept between the frames of its fade.
    menu_layer: Option<Pixmap>,
    /// What the view asks of its window, the first first.
    requests: VecDeque<Request>,
    /// A press on rows that may drag them.
    drag: Option<Drag>,
    /// Files dragged over the window from outside it, or out of it and
    /// back: where they are, and the files when they are this window's.
    drag_over: Option<((i32, i32), Vec<PathBuf>)>,
    /// A marquee selecting rows.
    marquee: Option<Marquee>,
    /// What `Ctrl+Z` takes back, the last last.
    undo: Vec<Undo>,
    /// The tooltip of the toolbar button the pointer rests on.
    tooltip: Dwell<Action>,
}

impl FilesView {
    /// Files on a desktop described by `info`, for the user whose home is
    /// `home`, open at the files folder, made if it isn't there yet.
    /// Without a client, files neither open nor download.
    #[must_use]
    pub fn new(info: ShellInfo, home: PathBuf) -> Self {
        let (width, height) = super::WINDOW_SIZE;
        let dir = info.files_dir.clone();
        // A folder that can't be made says so when it is listed.
        let _ = std::fs::create_dir_all(&dir);
        let mut view = Self {
            style: ShellStyle::resolve(&info.theme),
            info,
            client: None,
            icon_dirs: apps::default_icon_dirs(&home),
            home,
            dir: dir.clone(),
            watch: DirWatch::new(),
            back: Vec::new(),
            forward: Vec::new(),
            entries: Vec::new(),
            shown: Vec::new(),
            sort: (Column::Name, false),
            show_hidden: false,
            search: TextField::default(),
            selected: HashSet::new(),
            anchor: None,
            cursor: None,
            clipboard: Clipboard::NoFiles,
            rename: None,
            menu: None,
            path: None,
            properties: None,
            notice: None,
            focus: Focus::List,
            keyboard: false,
            focused: true,
            pointer: None,
            hits: Vec::new(),
            pressed: None,
            scroll: SmoothScroll::default(),
            size: (
                i32::try_from(width).unwrap_or(0),
                i32::try_from(height).unwrap_or(0),
            ),
            last_press: None,
            drawn_menu: None,
            menu_shown: Tween::settled(0.0),
            now: Instant::now(),
            aim: SubmenuAim::default(),
            layer: None,
            menu_layer: None,
            requests: VecDeque::new(),
            drag: None,
            drag_over: None,
            marquee: None,
            undo: Vec::new(),
            tooltip: Dwell::default(),
        };
        view.show(dir);
        view
    }

    /// Opens at `dir` instead of the files folder, such as a folder on the
    /// desktop; a folder that doesn't list says so and stays at the files
    /// folder.
    #[must_use]
    pub fn at(mut self, dir: PathBuf) -> Self {
        if dir == self.place_path(Place::Desktop) && !dir.exists() {
            let _ = std::fs::create_dir_all(&dir);
        }
        let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
        self.show(dir);
        self
    }

    /// Opens at the Trash instead of the files folder.
    #[must_use]
    pub fn trash(mut self) -> Self {
        self.show(self.place_path(Place::Trash));
        self
    }

    /// Opens and downloads files through the desktop's `client`.
    #[must_use]
    pub fn with_client(mut self, client: ShellClient) -> Self {
        self.client = Some(client);
        self
    }

    // ---- Places and navigation ----------------------------------------------

    fn place_path(&self, place: Place) -> PathBuf {
        match place {
            Place::Home => self.home.clone(),
            Place::Files => self.info.files_dir.clone(),
            Place::Downloads => self.home.join("Downloads"),
            Place::Desktop => self.home.join("Desktop"),
            Place::Trash => trash::files_dir(&self.home),
        }
    }

    /// Whether the Trash is shown.
    fn in_trash(&self) -> bool {
        self.dir == self.place_path(Place::Trash)
    }

    /// What `path` holds: the Trash's items as what they were called.
    fn list_dir(&self, path: &Path) -> io::Result<Vec<Entry>> {
        if *path == self.place_path(Place::Trash) {
            list_trash(&self.home)
        } else {
            list(path, &self.icon_dirs)
        }
    }

    /// The sidebar entry holding `dir` most closely, or none.
    fn selected_place(&self) -> usize {
        Place::ALL
            .iter()
            .enumerate()
            .map(|(index, &place)| (index, self.place_path(place)))
            .filter(|(_, path)| self.dir.starts_with(path))
            .max_by_key(|(_, path)| path.components().count())
            .map_or(usize::MAX, |(index, _)| index)
    }

    /// Where Up stops: the Trash in it, the home when `dir` is in it, else
    /// the files folder.
    fn root(&self) -> &Path {
        if self.in_trash() {
            &self.dir
        } else if self.dir.starts_with(&self.home) {
            &self.home
        } else {
            &self.info.files_dir
        }
    }

    /// The folders from the root to `dir`, each with its label: a place's
    /// name where it is one, else its own.
    fn crumbs(&self) -> Vec<(PathBuf, String)> {
        let root = self.root().to_path_buf();
        let mut paths = vec![root.clone()];
        if let Ok(rest) = self.dir.strip_prefix(&root) {
            for component in rest.components() {
                let next = paths
                    .last()
                    .map(|last| last.join(component))
                    .unwrap_or_default();
                paths.push(next);
            }
        }
        paths
            .into_iter()
            .map(|path| {
                let place = Place::ALL
                    .into_iter()
                    .find(|&place| self.place_path(place) == path);
                let label = place.map_or_else(|| label(&path), |place| place.name().to_owned());
                (path, label)
            })
            .collect()
    }

    /// Watches `dir` for changes, plus where a link leads when `dir` is or
    /// goes through one: `DirWatch` never follows links itself, so Files
    /// resolves the folder it opened as the user.
    fn watch_dir(&mut self) {
        let mut paths = vec![self.dir.clone()];
        if let Ok(real) = std::fs::canonicalize(&self.dir)
            && real != self.dir
        {
            paths.push(real);
        }
        self.watch.set_paths(paths);
    }

    /// Shows `path`, its search, selection and scroll cleared; on failure,
    /// stays put with a notice.
    fn show(&mut self, path: PathBuf) -> bool {
        match self.list_dir(&path) {
            Ok(entries) => {
                self.dir = path;
                self.watch_dir();
                self.entries = entries;
                self.search.clear();
                self.notice = None;
                self.focus = Focus::List;
                self.drag = None;
                self.clear_selection();
                self.scroll.jump_to(0.0);
                self.resort();
                true
            }
            Err(error) => {
                self.notice = Some(failed("open", &[(label(&path), error)]).unwrap_or_default());
                false
            }
        }
    }

    /// Goes to `path`, remembering where it came from; coming up out of a
    /// folder selects that folder.
    fn go(&mut self, path: PathBuf, history: History) {
        self.commit_rename();
        self.menu = None;
        let from = self.dir.clone();
        if !self.show(path) {
            return;
        }
        match history {
            History::Push => {
                self.back.push(from.clone());
                self.forward.clear();
            }
            History::Back => self.forward.push(from.clone()),
            History::Forward => self.back.push(from.clone()),
        }
        let child = from
            .strip_prefix(&self.dir)
            .ok()
            .and_then(|rest| rest.components().next())
            .map(|child| child.as_os_str().to_owned());
        if let Some(child) = child {
            self.select_only(&child);
            self.reveal(&child);
        }
    }

    fn go_back(&mut self) {
        if let Some(path) = self.back.pop() {
            self.go(path, History::Back);
        }
    }

    fn go_forward(&mut self) {
        if let Some(path) = self.forward.pop() {
            self.go(path, History::Forward);
        }
    }

    fn go_up(&mut self) {
        if self.dir.as_path() == self.root() {
            return;
        }
        if let Some(parent) = self.dir.parent() {
            self.go(parent.to_path_buf(), History::Push);
        }
    }

    fn go_place(&mut self, place: Place) {
        if let Some(path) = self.place_dir(place) {
            self.go(path, History::Push);
        }
    }

    /// The folder of `place`, made first should it be one made on first
    /// use; on failure, `None` with a notice.
    fn place_dir(&mut self, place: Place) -> Option<PathBuf> {
        let path = self.place_path(place);
        if matches!(place, Place::Downloads | Place::Desktop)
            && let Err(error) = std::fs::create_dir_all(&path)
        {
            self.notice = failed("create", &[(place.name().to_owned(), error)]);
            return None;
        }
        Some(path)
    }

    /// Turns the breadcrumbs into a field holding the folder's path, all
    /// of it selected, to type where to go.
    fn open_path_bar(&mut self) {
        self.commit_rename();
        let mut field = TextField::new(&self.dir.to_string_lossy());
        field.select_all();
        self.path = Some(field);
    }

    /// Goes to the folder typed in the path field, which closes; the one
    /// shown only closes it. One that isn't there, isn't a folder or is
    /// out of the home says so, and the field stays open.
    fn go_to_typed(&mut self) {
        let Some(field) = self.path.take() else {
            return;
        };
        let typed = field.text().to_owned();
        let path = self.typed_path(&typed);
        if path == self.dir {
            return;
        }
        if !path.is_dir() {
            self.notice = Some(format!("\"{typed}\" isn't a folder."));
        } else if !self.reachable(&path) {
            self.notice = Some(format!("\"{typed}\" is outside the home folder."));
        } else {
            self.go(path.clone(), History::Push);
            if self.dir == path {
                return;
            }
        }
        self.path = Some(field);
    }

    /// The folder `typed` names: `~` is the home, a relative path is from
    /// the folder shown, and `.` and `..` are walked by name, as the
    /// breadcrumbs walk them.
    fn typed_path(&self, typed: &str) -> PathBuf {
        let path = match typed.strip_prefix('~') {
            Some("") => self.home.clone(),
            Some(rest) if rest.starts_with('/') => self.home.join(rest.trim_start_matches('/')),
            _ => self.dir.join(typed),
        };
        let mut walked = PathBuf::new();
        for component in path.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    walked.pop();
                }
                part => walked.push(part),
            }
        }
        walked
    }

    /// Whether Files goes to `path`: in the home or the files folder, as
    /// its places and breadcrumbs reach.
    fn reachable(&self, path: &Path) -> bool {
        path.starts_with(&self.home) || path.starts_with(&self.info.files_dir)
    }

    /// Lists `dir` again, keeping the selection and scroll by name; a
    /// folder that is gone gives way to its nearest ancestor that lists,
    /// watched in its place.
    fn refresh(&mut self) {
        loop {
            if let Ok(entries) = self.list_dir(&self.dir) {
                self.entries = entries;
                break;
            }
            self.notice = Some(format!("\"{}\" is no longer available.", label(&self.dir)));
            self.clear_selection();
            match self.dir.parent().map(Path::to_path_buf) {
                Some(parent) if self.dir.as_path() != self.root() => self.dir = parent,
                _ => {
                    self.entries.clear();
                    break;
                }
            }
        }
        self.watch_dir();
        self.resort();
    }

    fn resort(&mut self) {
        sort(&mut self.entries, self.sort.0, self.sort.1);
        self.filter();
    }

    /// Shows what the hidden-files switch and the search let through, and
    /// keeps the selection to it.
    fn filter(&mut self) {
        let query = self.search.text().to_lowercase();
        // What was trashed shows however it is called, to be restored.
        let show_hidden = self.show_hidden || self.in_trash();
        self.shown = (0..self.entries.len())
            .filter(|&index| {
                let entry = &self.entries[index];
                (show_hidden || !entry.hidden())
                    && (query.is_empty() || entry.label.to_lowercase().contains(&query))
            })
            .collect();
        let shown: HashSet<OsString> = self.shown_names().collect();
        self.selected.retain(|name| shown.contains(name));
        for kept in [&mut self.anchor, &mut self.cursor] {
            if kept.as_ref().is_some_and(|name| !shown.contains(name)) {
                *kept = None;
            }
        }
        if self
            .rename
            .as_ref()
            .is_some_and(|rename| !shown.contains(&rename.name))
        {
            self.rename = None;
        }
    }

    // ---- Selection ------------------------------------------------------------

    fn shown_names(&self) -> impl Iterator<Item = OsString> + '_ {
        self.shown
            .iter()
            .map(|&index| self.entries[index].name.clone())
    }

    fn shown_at(&self, position: usize) -> Option<&Entry> {
        self.entries.get(*self.shown.get(position)?)
    }

    fn position(&self, name: &OsStr) -> Option<usize> {
        self.shown
            .iter()
            .position(|&index| self.entries[index].name == name)
    }

    fn entry(&self, name: &OsStr) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.name == name)
    }

    fn select_only(&mut self, name: &OsStr) {
        self.selected = HashSet::from([name.to_owned()]);
        self.anchor = Some(name.to_owned());
        self.cursor = Some(name.to_owned());
    }

    fn clear_selection(&mut self) {
        self.selected.clear();
        self.anchor = None;
        self.cursor = None;
        self.last_press = None;
    }

    /// Selects the rows from the anchor to `to`, the cursor going there.
    fn select_to(&mut self, to: usize) {
        let from = self
            .anchor
            .as_deref()
            .and_then(|anchor| self.position(anchor))
            .unwrap_or(to);
        let names: Vec<OsString> = self
            .shown_names()
            .skip(from.min(to))
            .take(from.abs_diff(to) + 1)
            .collect();
        self.cursor = self.shown_at(to).map(|entry| entry.name.clone());
        self.selected = names.into_iter().collect();
        if self.anchor.is_none() {
            self.anchor.clone_from(&self.cursor);
        }
    }

    /// The selected names, in the order shown.
    fn targets(&self) -> Vec<OsString> {
        self.shown_names()
            .filter(|name| self.selected.contains(name))
            .collect()
    }

    /// The paths of [`FilesView::targets`].
    fn target_paths(&self) -> Vec<PathBuf> {
        self.targets()
            .into_iter()
            .map(|name| self.dir.join(name))
            .collect()
    }

    /// Scrolls the list so the row of `name` shows.
    fn reveal(&mut self, name: &OsStr) {
        if let Some(position) = self.position(name) {
            self.reveal_row(position);
        }
    }

    /// Glides the list to show the `position`th row, if it doesn't.
    fn reveal_row(&mut self, position: usize) {
        let layout = self.layout();
        let row = layout.row(position, 0);
        let height = layout.list.height();
        let scroll = self.scroll_target();
        let target = if row.y() - LIST_PADDING < scroll {
            row.y() - LIST_PADDING
        } else if row.bottom() + LIST_PADDING > scroll + height {
            row.bottom() + LIST_PADDING - height
        } else {
            return;
        };
        let target = to_f32(target).clamp(0.0, self.max_scroll());
        self.scroll.scroll_to(target, Instant::now());
    }

    /// Where the list is scrolling to, in whole pixels.
    fn scroll_target(&self) -> i32 {
        to_i32(self.scroll.target().round())
    }

    fn layout(&self) -> Layout {
        Layout::new(self.size, self.notice.is_some())
    }

    /// The list's height with every row shown.
    fn content_height(&self) -> i32 {
        let rows = i32::try_from(self.shown.len()).unwrap_or(i32::MAX);
        rows.saturating_mul(ROW).saturating_add(2 * LIST_PADDING)
    }

    /// How far the list scrolls.
    fn max_scroll(&self) -> f32 {
        to_f32((self.content_height() - self.layout().list.height()).max(0))
    }

    /// Keeps the list within its length, at once.
    fn clamp_scroll(&mut self) {
        self.scroll.clamp(self.max_scroll());
    }

    // ---- What the items do ----------------------------------------------------

    /// Opens `name`, or the cursor's item: a folder here, a file with its
    /// default app.
    fn open(&mut self, name: Option<OsString>) {
        self.open_with(name, None);
    }

    /// Opens `name`, or the cursor's item: a folder here, a file with the
    /// app `app_id` names or else its default app.
    fn open_with(&mut self, name: Option<OsString>, app_id: Option<String>) {
        // What is in the Trash is restored before it is opened.
        if self.in_trash() {
            return;
        }
        let Some(name) = name.or_else(|| self.cursor.clone()) else {
            return;
        };
        let Some(entry) = self.entry(&name) else {
            return;
        };
        let path = self.dir.join(&name);
        if entry.is_folder() {
            self.go(path, History::Push);
        } else {
            let label = entry.label.clone();
            self.request("open", &label, &ShellRequest::Open { path, app_id });
        }
    }

    /// Shows the one item selected in Quick Look, when it isn't a folder.
    fn preview(&mut self) {
        let targets = self.targets();
        let [name] = targets.as_slice() else {
            return;
        };
        let Some(entry) = self.entry(name).filter(|entry| !entry.is_folder()) else {
            return;
        };
        let label = entry.label.clone();
        let path = self.dir.join(name);
        self.request("preview", &label, &ShellRequest::Preview { path });
    }

    /// The apps that open `name`, its default first, when it alone is
    /// selected and is a regular file; none when the desktop can't say.
    fn handlers(&mut self, name: &OsStr) -> Vec<FileHandler> {
        let regular = self
            .entry(name)
            .is_some_and(|entry| entry.regular && !entry.is_folder());
        if self.selected.len() != 1 || !regular {
            return Vec::new();
        }
        let path = self.dir.join(name);
        self.client
            .as_mut()
            .and_then(|client| client.handlers(&path).ok())
            .unwrap_or_default()
    }

    /// The selected item's path in the files folder, joined with `/`, when
    /// it alone is selected and is a regular file the person can download.
    fn download_path(&self) -> Option<String> {
        let [name] = self.targets().try_into().ok()?;
        if !self.entry(&name)?.regular {
            return None;
        }
        let path = self.dir.join(name);
        let relative = path.strip_prefix(&self.info.files_dir).ok()?;
        let segments: Option<Vec<&str>> = relative
            .components()
            .map(|component| match component {
                Component::Normal(segment) => segment.to_str(),
                _ => None,
            })
            .collect();
        Some(segments?.join("/"))
    }

    fn download(&mut self) {
        let Some(path) = self.download_path() else {
            return;
        };
        let label = path.rsplit('/').next().unwrap_or_default().to_owned();
        self.request("download", &label, &ShellRequest::Download { path });
    }

    /// Asks the desktop to `verb` the item `label` with `request`, with a
    /// notice when it can't.
    fn request(&mut self, verb: &str, label: &str, request: &ShellRequest) {
        let Some(client) = &mut self.client else {
            return;
        };
        match client.request(request) {
            Ok(info) => {
                self.style = ShellStyle::resolve(&info.theme);
                self.info = info;
                self.notice = None;
            }
            Err(error) => self.notice = Some(format!("Couldn't {verb} \"{label}\": {error}.")),
        }
    }

    /// Reads the desktop's theme again; returns whether it changed.
    fn refresh_info(&mut self) -> bool {
        let Some(client) = &mut self.client else {
            return false;
        };
        let Ok(info) = client.request(&ShellRequest::GetInfo) else {
            return false;
        };
        let changed = info != self.info;
        self.style = ShellStyle::resolve(&info.theme);
        self.info = info;
        changed
    }

    /// Puts the selection on the clipboard, `cut` to be moved where it is
    /// pasted, or copied.
    fn set_clipboard(&mut self, cut: bool) {
        let paths = self.target_paths();
        if !paths.is_empty() {
            self.clipboard = Clipboard::Own {
                cut,
                paths: paths.clone(),
            };
            self.requests
                .push_back(Request::Copy(Copied::Files { cut, paths }));
        }
    }

    /// Puts the selection's paths, one per line, on the clipboard as text.
    fn copy_paths(&mut self) {
        let paths: Vec<String> = self
            .target_paths()
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        if !paths.is_empty() {
            self.clipboard = Clipboard::NoFiles;
            self.requests
                .push_back(Request::Copy(Copied::Text(paths.join("\n"))));
        }
    }

    /// Pastes files into the folder: moves them if they were `cut`,
    /// emptying the clipboard once all moved, else copies them; never
    /// over anything, and never a folder into itself.
    fn paste(&mut self, cut: bool, paths: &[PathBuf]) {
        let dir = self.dir.clone();
        if cut {
            if self.move_to(paths, &dir) {
                self.requests.push_back(Request::ClearClipboard);
            }
        } else {
            self.copy_to(paths, &dir, "paste");
        }
    }

    /// Copies `paths` into `dir`, never over anything and never a folder
    /// into itself; whether all were copied. What failed, saying it
    /// couldn't `verb`, is said in the notice.
    fn copy_to(&mut self, paths: &[PathBuf], dir: &Path, verb: &str) -> bool {
        if self.refuse_into_itself(paths, dir) {
            return false;
        }
        let (made, failures) = collect(paths.iter().map(|path| (path, copy_into(path, dir))));
        let copied = failures.is_empty();
        self.finish(verb, (made, failures));
        copied
    }

    /// Whether any of `paths` is a folder `dir` is in, saying so.
    fn refuse_into_itself(&mut self, paths: &[PathBuf], dir: &Path) -> bool {
        let into_itself = any_into_itself(paths, dir);
        if into_itself {
            self.notice = Some("Can't put a folder into itself.".to_owned());
        }
        into_itself
    }

    /// Moves `paths` into `dir`, never over anything and never a folder
    /// into itself, so `Ctrl+Z` takes it back; whether all of them moved.
    fn move_to(&mut self, paths: &[PathBuf], dir: &Path) -> bool {
        if self.refuse_into_itself(paths, dir) {
            return false;
        }
        let before_ids: std::collections::HashMap<PathBuf, Option<FileId>> = paths
            .iter()
            .map(|path| (path.clone(), file_id(path)))
            .collect();
        let (moves, failures) = move_all(paths, dir);
        let made = moves.iter().map(|(_, to)| to.clone()).collect();
        if !moves.is_empty() {
            let tracked = moves
                .into_iter()
                .map(|(from, to)| {
                    let before_id = before_ids.get(&from).copied().flatten();
                    let after_id = file_id(&to);
                    MovedItem {
                        from,
                        to,
                        before_id,
                        after_id,
                    }
                })
                .collect();
            self.push_undo(Undo::Move(tracked));
        }
        let all_moved = failures.is_empty();
        self.finish("move", (made, failures));
        all_moved
    }

    /// Moves `paths` to the Trash, so `Ctrl+Z` takes it back; whether all
    /// of them went.
    fn move_to_trash(&mut self, paths: &[PathBuf]) -> bool {
        let mut trashed = Vec::new();
        let mut failures = Vec::new();
        let files = trash::files_dir(&self.home);
        for original in paths {
            let original = original.clone();
            let before_id = file_id(&original);
            let name = original.file_name().unwrap_or_default().to_owned();
            match trash::move_to_trash(&self.home, &original) {
                Ok(item) => {
                    let trash_id = file_id(&files.join(&item.name));
                    trashed.push(TrashedItem {
                        name: item.name,
                        original,
                        before_id,
                        trash_id,
                    });
                }
                Err(error) => failures.push((name.to_string_lossy().into_owned(), error)),
            }
        }
        if !trashed.is_empty() {
            self.push_undo(Undo::Trash(trashed));
        }
        let all = failures.is_empty();
        self.finish("move to the Trash", (Vec::new(), failures));
        all
    }

    /// Moves the Trash's items `names` back where they were.
    fn restore(&mut self, names: &[OsString]) {
        let failures = names
            .iter()
            .filter_map(|name| {
                let error = trash::restore_from_trash(&self.home, name).err()?;
                Some((self.shown_label(name), error))
            })
            .collect();
        self.finish("restore", (Vec::new(), failures));
    }

    fn empty_trash(&mut self) {
        let failures = trash::empty_trash(&self.home)
            .err()
            .map(|error| ("Trash".to_owned(), error))
            .into_iter()
            .collect();
        self.forget_deleted();
        self.finish("empty", (Vec::new(), failures));
    }

    /// Drops from what `Ctrl+Z` takes back the moves to the Trash of items
    /// since deleted from it for good.
    fn forget_deleted(&mut self) {
        let files = trash::files_dir(&self.home);
        for undo in &mut self.undo {
            if let Undo::Trash(items) = undo {
                items.retain(|item| std::fs::symlink_metadata(files.join(&item.name)).is_ok());
            }
        }
        self.undo
            .retain(|undo| !matches!(undo, Undo::Trash(items) if items.is_empty()));
    }

    fn push_undo(&mut self, undo: Undo) {
        if self.undo.len() == UNDO_DEPTH {
            self.undo.remove(0);
        }
        self.undo.push(undo);
    }

    /// Takes back the last move, rename or move to the Trash.
    fn undo(&mut self) {
        let Some(undo) = self.undo.pop() else {
            return;
        };
        let mut retargets: Vec<(Option<FileId>, PathBuf, PathBuf, Option<FileId>)> = Vec::new();
        let outcome = match undo {
            Undo::Move(moves) => collect(moves.iter().map(|item| {
                let back = if !same_file(&item.to, item.after_id) {
                    Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "the item changed since it was moved",
                    ))
                } else if let (Some(dir), Some(name)) = (item.from.parent(), item.from.file_name())
                {
                    let restored = move_into_as(&item.to, dir, name);
                    if let Ok(ref actual) = restored {
                        let restored_id = file_id(actual);
                        if actual != &item.from || restored_id != item.before_id {
                            retargets.push((
                                item.before_id,
                                item.from.clone(),
                                actual.clone(),
                                restored_id,
                            ));
                        }
                    }
                    restored
                } else {
                    Err(io::ErrorKind::InvalidInput.into())
                };
                (&item.to, back)
            })),
            Undo::Rename(from, to, id) => {
                let back = if same_file(&to, id) {
                    rename(&to, &from).map(|()| from.clone())
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "the item changed since it was renamed",
                    ))
                };
                collect(std::iter::once((&to, back)))
            }
            Undo::Trash(items) => {
                let mut outcome: Outcome = (Vec::new(), Vec::new());
                let files = trash::files_dir(&self.home);
                for item in items {
                    if !same_file(&files.join(&item.name), item.trash_id) {
                        outcome.1.push((
                            item.name.to_string_lossy().into_owned(),
                            io::Error::new(
                                io::ErrorKind::NotFound,
                                "the item changed since it was trashed",
                            ),
                        ));
                        continue;
                    }
                    match trash::restore_from_trash(&self.home, &item.name) {
                        Ok(path) => {
                            let restored_id = file_id(&path);
                            if path != item.original || restored_id != item.before_id {
                                retargets.push((
                                    item.before_id,
                                    item.original,
                                    path.clone(),
                                    restored_id,
                                ));
                            }
                            outcome.0.push(path);
                        }
                        Err(error) => {
                            outcome
                                .1
                                .push((item.name.to_string_lossy().into_owned(), error));
                        }
                    }
                }
                outcome
            }
        };
        for (old_id, old, new, new_id) in retargets {
            retarget_undo(&mut self.undo, old_id, &old, &new, new_id);
        }
        self.finish("undo", outcome);
    }

    /// What the item `name` shows as.
    fn shown_label(&self, name: &OsStr) -> String {
        self.entry(name).map_or_else(
            || name.to_string_lossy().into_owned(),
            |entry| entry.label.clone(),
        )
    }

    /// Lists `dir` again after an operation: what it `made` selected, the
    /// first in view, and a notice of what failed.
    fn finish(&mut self, verb: &str, (made, failures): Outcome) {
        self.refresh();
        self.notice = failed(verb, &failures);
        let made: Vec<OsString> = made
            .iter()
            .filter(|path| path.parent() == Some(self.dir.as_path()))
            .filter_map(|path| path.file_name().map(OsStr::to_owned))
            .collect();
        if let Some(first) = made.first() {
            self.select_only(first);
            self.selected.extend(made.iter().cloned());
            self.reveal(first);
        }
    }

    /// Makes a new folder and starts renaming it, all its name selected.
    fn create_folder(&mut self) {
        if self.create(new_folder, "New folder")
            && let Some(rename) = &mut self.rename
        {
            rename.field.select_all();
        }
    }

    /// Makes a new empty text file and starts renaming it, "Untitled"
    /// selected.
    fn create_text_file(&mut self) {
        self.create(new_text_file, UNTITLED);
    }

    /// Makes a new item in the folder with `new_item`, as `name` or
    /// numbered, and starts renaming it; whether it was made.
    fn create(&mut self, new_item: fn(&Path) -> io::Result<PathBuf>, name: &str) -> bool {
        self.search.clear();
        let made = new_item(&self.dir);
        let made_name = made
            .as_ref()
            .ok()
            .and_then(|path| path.file_name())
            .map(OsStr::to_owned);
        let outcome = match made {
            Ok(path) => (vec![path], Vec::new()),
            Err(error) => (Vec::new(), vec![(name.to_owned(), error)]),
        };
        self.finish("create", outcome);
        let Some(made_name) = made_name else {
            return false;
        };
        self.start_rename(&made_name);
        true
    }

    /// Asks the desktop to open a terminal in the folder `name`, or else
    /// the folder shown.
    fn open_terminal(&mut self, name: Option<OsString>) {
        let path = name.map_or_else(|| self.dir.clone(), |name| self.dir.join(name));
        let label = label(&path);
        self.request(
            "open a terminal in",
            &label,
            &ShellRequest::OpenTerminal { path },
        );
    }

    /// Shows the Properties card of `name`, or the cursor's item.
    fn show_properties(&mut self, name: Option<OsString>) {
        if self.in_trash() {
            return;
        }
        let Some(name) = name.or_else(|| self.cursor.clone()) else {
            return;
        };
        // The folder is opened as it is listed, through any link to it;
        // the item itself is read without following it.
        let read =
            std::fs::File::open(&self.dir).and_then(|dir| Properties::read(dir, &name, &self.dir));
        match read {
            Ok(properties) => self.properties = Some(properties),
            Err(error) => {
                let failures = [(self.shown_label(&name), error)];
                self.notice = failed("read the properties of", &failures);
            }
        }
    }

    /// Where the Properties card showing has its parts: centered in the
    /// window.
    fn properties_layout(&self) -> Option<PropertiesLayout> {
        let properties = self.properties.as_ref()?;
        let window = Rect::new_clamped(0, 0, self.size.0, self.size.1);
        Some(properties_layout(window, properties.rows().len()))
    }

    /// Starts renaming `name` in place, its stem selected.
    fn start_rename(&mut self, name: &OsStr) {
        let Some(entry) = self.entry(name) else {
            return;
        };
        // The file is renamed, whatever it shows as.
        let shown = entry.name.to_string_lossy();
        let mut field = TextField::new(&shown);
        let stem = match shown.rfind('.') {
            Some(dot) if dot > 0 && !entry.is_folder() => dot,
            _ => shown.len(),
        };
        field.select(0..stem);
        self.rename = Some(Rename {
            name: name.to_owned(),
            field,
        });
        self.reveal(name);
    }

    /// Renames the item being renamed to what was typed, if it changed and
    /// is a valid name nobody has.
    fn commit_rename(&mut self) {
        let Some(Rename { name, field }) = self.rename.take() else {
            return;
        };
        let typed = field.text();
        if typed.trim().is_empty() || OsStr::new(typed) == name {
            return;
        }
        if typed.contains(['/', '\0']) || typed == "." || typed == ".." {
            self.notice = Some(format!("\"{typed}\" isn't a valid name."));
            return;
        }
        let (from, to) = (self.dir.join(&name), self.dir.join(typed));
        match rename(&from, &to) {
            Ok(()) => {
                let id = file_id(&to);
                self.push_undo(Undo::Rename(from, to.clone(), id));
                self.finish("rename", (vec![to], Vec::new()));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                self.notice = Some(format!("\"{typed}\" already exists."));
            }
            Err(error) => {
                let label = name.to_string_lossy().into_owned();
                self.notice = failed("rename", &[(label, error)]);
            }
        }
    }

    /// Deletes `names` for good, from the Trash or the folder.
    fn delete(&mut self, names: &[OsString]) {
        let failures = names
            .iter()
            .filter_map(|name| {
                let deleted = if self.in_trash() {
                    trash::delete_permanently(&self.home, name)
                } else {
                    remove(&self.dir.join(name))
                };
                Some((self.shown_label(name), deleted.err()?))
            })
            .collect();
        if self.in_trash() {
            self.forget_deleted();
        }
        self.finish("delete", (Vec::new(), failures));
    }

    fn toggle_hidden(&mut self) {
        self.show_hidden = !self.show_hidden;
        self.filter();
    }

    fn sort_by(&mut self, column: Column) {
        self.sort = if self.sort.0 == column {
            (column, !self.sort.1)
        } else {
            // Newest and largest first; names and types from A.
            (column, matches!(column, Column::Modified | Column::Size))
        };
        self.resort();
    }

    // ---- Menus ------------------------------------------------------------------

    /// The menu for a right click on the row of `target`, with an `Open
    /// with` submenu of `handlers`, its default first, when it has any.
    fn item_menu(&self, at: (i32, i32), target: OsString, handlers: Vec<FileHandler>) -> Menu {
        if self.in_trash() {
            let restore = vec![Line::Item(Item::Restore)];
            let delete = vec![Line::Item(Item::DeletePermanently)];
            return Menu::new(at, vec![restore, delete], Some(target));
        }
        let open_with = OpenWith::new(&self.dir.join(&target), handlers);
        let mut open = vec![Line::Item(Item::Open)];
        if open_with.is_some() {
            open.push(Line::Item(Item::OpenWith));
        }
        if self.real_folder(&self.dir.join(&target)) {
            open.push(Line::Item(Item::OpenInTerminal));
        }
        if self.download_path().is_some() {
            open.push(Line::Item(Item::Download));
        }
        let mut edit = vec![Line::Item(Item::Cut), Line::Item(Item::Copy)];
        if self.clipboard.has_files() {
            edit.push(Line::Item(Item::Paste));
        }
        edit.push(Line::Item(Item::CopyPath));
        let mut change = Vec::new();
        if self.selected.len() == 1 {
            change.push(Line::Item(Item::Rename));
        }
        change.push(Line::Item(Item::MoveToTrash));
        let properties = vec![Line::Item(Item::Properties)];
        let mut menu = Menu::new(at, vec![open, edit, change, properties], Some(target));
        menu.open_with = open_with;
        menu
    }

    /// The menu for a right click on the list around the rows.
    fn background_menu(&self, at: (i32, i32)) -> Menu {
        if self.in_trash() {
            let empty = if self.entries.is_empty() {
                Vec::new()
            } else {
                vec![Line::Item(Item::EmptyTrash)]
            };
            return Menu::new(at, vec![empty, vec![Line::Item(Item::Refresh)]], None);
        }
        let mut make = vec![Line::Item(Item::NewFolder), Line::Item(Item::NewTextFile)];
        if self.clipboard.has_files() {
            make.push(Line::Item(Item::Paste));
        }
        let mut terminal = Vec::new();
        if self.real_folder(&self.dir) {
            terminal.push(Line::Item(Item::OpenInTerminal));
        }
        let view = vec![Line::Item(Item::ToggleHidden), Line::Item(Item::Refresh)];
        Menu::new(at, vec![make, terminal, view], None)
    }

    /// Whether a terminal opens in the folder at `path`: the home or a
    /// real folder in it, reached through no link, as the desktop checks
    /// before opening one.
    fn real_folder(&self, path: &Path) -> bool {
        open_home_folder(&self.home, path, |_| Ok(())).is_ok()
    }

    /// The menu for a right click on the sidebar's Trash: open it, and
    /// empty it while anything is in it.
    fn trash_menu(&self, at: (i32, i32)) -> Menu {
        let open = vec![Line::Item(Item::OpenTrash)];
        let empty = if trash::is_empty(&self.home) {
            Vec::new()
        } else {
            vec![Line::Item(Item::EmptyTrash)]
        };
        Menu::new(at, vec![open, empty], None)
    }

    /// Asks before emptying the Trash, in a menu at `at`, unless nothing
    /// is in it.
    fn confirm_empty_trash(&mut self, at: (i32, i32)) {
        if !trash::is_empty(&self.home) {
            let question = "Permanently delete everything in the Trash?".to_owned();
            self.confirm(at, question, Item::ConfirmEmptyTrash);
        }
    }

    /// Asks `question` in a menu at `at`, its `yes` lit and `Cancel` after.
    fn confirm(&mut self, at: (i32, i32), question: String, yes: Item) {
        let mut menu = Menu::new(
            at,
            vec![
                vec![Line::Caption(question)],
                vec![Line::Item(yes), Line::Item(Item::Cancel)],
            ],
            None,
        );
        let first = menu.items().next();
        menu.highlight = first;
        self.menu = Some(menu);
    }

    /// Runs the open menu's `index`th line, if it is an item: `Open with`
    /// opens its submenu, with its first item lit when from the
    /// `keyboard`.
    fn run_menu(&mut self, index: usize, keyboard: bool) {
        let Some(mut menu) = self.menu.take() else {
            return;
        };
        let Some(&Line::Item(item)) = menu.lines.get(index) else {
            self.menu = Some(menu);
            return;
        };
        match item {
            Item::Open => self.open(menu.target),
            Item::OpenWith => {
                menu.highlight = Some(index);
                if let Some(open_with) = &mut menu.open_with {
                    open_with.open(keyboard);
                }
                self.menu = Some(menu);
            }
            Item::Download => self.download(),
            Item::Cut => self.set_clipboard(true),
            Item::Copy => self.set_clipboard(false),
            Item::Paste => self.requests.push_back(Request::Paste),
            Item::CopyPath => self.copy_paths(),
            Item::Rename => {
                if let Some(target) = menu.target {
                    self.start_rename(&target);
                }
            }
            Item::MoveToTrash => {
                self.move_to_trash(&self.target_paths());
            }
            Item::Restore => self.restore(&self.targets()),
            Item::DeletePermanently => self.delete(&self.targets()),
            Item::EmptyTrash => self.confirm_empty_trash(menu.at),
            Item::NewFolder => self.create_folder(),
            Item::NewTextFile => self.create_text_file(),
            Item::OpenInTerminal => self.open_terminal(menu.target),
            Item::Properties => self.show_properties(menu.target),
            Item::ToggleHidden => self.toggle_hidden(),
            Item::Refresh => self.refresh(),
            Item::OpenTrash => self.go_place(Place::Trash),
            Item::ConfirmEmptyTrash => self.empty_trash(),
            Item::Cancel => {}
        }
    }

    /// Chooses the `Open with` submenu's `index`th line: the file opens
    /// with its app, or the app becomes the default for files of its type,
    /// and the menu closes; `Change default…` turns the submenu into that
    /// pick.
    fn choose_open_with(&mut self, index: usize) {
        let choice = self
            .menu
            .as_mut()
            .and_then(|menu| menu.open_with.as_mut())
            .and_then(|open_with| open_with.choose(index));
        let Some(choice) = choice else {
            return;
        };
        let Some(menu) = self.menu.take() else {
            return;
        };
        match choice {
            Choice::Open(app_id) => self.open_with(menu.target, Some(app_id)),
            Choice::SetDefault(app_id) => self.set_default(menu.target, app_id),
        }
    }

    /// Makes the app `app_id` names the default for files of the type of
    /// `name`.
    fn set_default(&mut self, name: Option<OsString>, app_id: String) {
        let Some(entry) = name.and_then(|name| self.entry(&name)) else {
            return;
        };
        let (path, label) = (self.dir.join(&entry.name), entry.label.clone());
        self.request(
            "change the default app for",
            &label,
            &ShellRequest::SetDefaultHandler { path, app_id },
        );
    }

    // ---- Input ------------------------------------------------------------------

    /// The click target at `x`, `y`: the last drawn there wins.
    fn hit_at(&self, x: i32, y: i32) -> Option<Action> {
        self.hits
            .iter()
            .rev()
            .find(|(rect, _)| rect.contains(x, y))
            .map(|&(_, action)| action)
    }

    fn hovered(&self) -> Option<Action> {
        let (x, y) = self.pointer?;
        self.hit_at(x, y)
    }

    /// Lights what the pointer at `at` is on in the open menu, `hovered`,
    /// as [`Menu::hover`] does, but leaves the `Open with` submenu open
    /// while the pointer heads for it across the menu's other items.
    /// Returns whether that changed anything.
    fn hover_menu(&mut self, at: (i32, i32), hovered: Option<Action>, now: Instant) -> bool {
        let Some(menu) = &mut self.menu else {
            return false;
        };
        let on = menu.on(at, hovered);
        let open = |menu: &Menu| menu.open_with.as_ref().is_some_and(OpenWith::is_open);
        let submenu = menu.submenu.filter(|_| open(menu));
        let was_holding = self.aim.is_holding();
        match submenu {
            Some(submenu) if submenu.contains(at.0, at.1) => self.aim.reset(),
            Some(submenu) if self.aim.heads_for(at, submenu, now) => return !was_holding,
            _ => {}
        }
        let lit = menu.hover(on);
        match (submenu.is_some(), open(menu)) {
            // A move toward the submenu just opened starts here.
            (false, true) => self.aim.start(at, now),
            (_, false) => self.aim.reset(),
            (true, true) => {}
        }
        lit
    }

    /// What the tooltip of `action` says, for the toolbar's buttons that
    /// show only a glyph.
    const fn tooltip_text(&self, action: Action) -> Option<&'static str> {
        match action {
            Action::Back => Some("Back"),
            Action::Forward => Some("Forward"),
            Action::Up => Some("Up"),
            Action::NewFolder => Some("New folder"),
            Action::ToggleHidden if self.show_hidden => Some("Hide hidden files"),
            Action::ToggleHidden => Some("Show hidden files"),
            _ => None,
        }
    }

    /// The button the pointer rests on that has a tooltip, unless a menu
    /// is open or rows are dragged.
    fn tooltip_target(&self) -> Option<Action> {
        self.hovered().filter(|&action| {
            self.menu.is_none()
                && self.properties.is_none()
                && self.drag.is_none()
                && self.tooltip_text(action).is_some()
        })
    }

    /// The name of the row `action` is, if it is one.
    fn row_name(&self, action: Option<Action>) -> Option<OsString> {
        match action {
            Some(Action::Row(position)) => self.shown_at(position).map(|entry| entry.name.clone()),
            _ => None,
        }
    }

    fn press(&mut self, (x, y): (i32, i32), modifiers: u32) {
        self.drag = None;
        self.marquee = None;
        self.pressed = None;
        // The Properties card is modal: a press on its Close button or off
        // it closes it, and nothing beneath takes the press.
        if let Some(layout) = self.properties_layout() {
            if layout.close.contains(x, y) || !layout.card.contains(x, y) {
                self.properties = None;
            }
            return;
        }
        let hovered = self.hovered();
        if let Some(menu) = &self.menu {
            self.aim.reset();
            match menu.on((x, y), hovered) {
                Some(Action::Submenu(index)) => self.choose_open_with(index),
                Some(Action::Menu(index)) => self.run_menu(index, false),
                _ if menu.contains(x, y) => {}
                _ => self.menu = None,
            }
            return;
        }
        if hovered == Some(Action::PathField) {
            if let Some(field) = &mut self.path {
                field.click_at(x);
            }
            return;
        }
        // A press anywhere else gives up the typed path.
        self.path = None;
        let Some(action) = hovered else {
            return;
        };
        if action == Action::RenameField {
            if let Some(rename) = &mut self.rename {
                rename.field.click_at(x);
            }
            return;
        }
        let row = self.row_name(hovered);
        self.commit_rename();
        if !matches!(action, Action::SearchField | Action::ClearSearch) {
            self.focus = Focus::List;
        }
        match action {
            Action::SearchField => {
                self.focus = Focus::Search;
                self.search.click_at(x);
            }
            Action::Row(_) => {
                if let Some(name) = row {
                    self.press_row(name, (x, y), modifiers);
                }
            }
            Action::Background => self.start_marquee((x, y), modifiers),
            Action::PathBar => self.open_path_bar(),
            Action::RenameField
            | Action::PathField
            | Action::CloseProperties
            | Action::Menu(_)
            | Action::Submenu(_) => {}
            // A button acts when the pointer comes up on it.
            _ => self.pressed = Some(action),
        }
    }

    /// Runs the button `action`, let go at `x`, `y`.
    fn activate(&mut self, action: Action, (x, y): (i32, i32)) {
        match action {
            Action::Place(place) => self.go_place(place),
            Action::Back => self.go_back(),
            Action::Forward => self.go_forward(),
            Action::Up => self.go_up(),
            Action::Crumb(depth) => {
                if let Some((path, _)) = self.crumbs().into_iter().nth(depth) {
                    self.go(path, History::Push);
                }
            }
            Action::ClearSearch => {
                self.search.clear();
                self.filter();
            }
            Action::NewFolder => self.create_folder(),
            Action::ToggleHidden => self.toggle_hidden(),
            Action::EmptyTrash => {
                let at = self.hits.iter().find(|(_, hit)| *hit == Action::EmptyTrash);
                let at = at.map_or((x, y), |(rect, _)| (rect.x(), rect.bottom() + 4));
                self.confirm_empty_trash(at);
            }
            Action::Sort(column) => self.sort_by(column),
            Action::DismissNotice => self.notice = None,
            Action::SearchField
            | Action::Row(_)
            | Action::Background
            | Action::RenameField
            | Action::PathBar
            | Action::PathField
            | Action::CloseProperties
            | Action::Menu(_)
            | Action::Submenu(_) => {}
        }
    }

    /// A press at `at` on the row of `name`, as [`FilesView::click_row`]
    /// has it, that drags the selection once it moves; a plain press on
    /// one of several selected rows keeps them all for the drag.
    fn press_row(&mut self, name: OsString, at: (i32, i32), modifiers: u32) {
        let plain = modifiers & (SHIFT | CONTROL) == 0;
        let keep = plain && self.selected.len() > 1 && self.selected.contains(&name);
        if !keep {
            self.click_row(name.clone(), at, modifiers);
        }
        if plain && !self.in_trash() && self.selected.contains(&name) {
            self.drag = Some(Drag {
                from: at,
                paths: self.target_paths(),
                moving: false,
                collapse: keep.then_some(name),
            });
        }
    }

    /// Where the dragged `paths` go when dropped on `action`: a place, a
    /// breadcrumb, a folder's row not among them, or else the folder
    /// shown, but neither where they all are nor into one of them. Files
    /// dragged in from another app are known only once dropped: with no
    /// `paths`, only the Trash and the Trash's folders refuse them.
    fn drop_target(&self, action: Option<Action>, paths: &[PathBuf]) -> Option<Target> {
        let dir = match action {
            Some(Action::Place(Place::Trash)) => {
                let trashable = paths
                    .iter()
                    .all(|path| trash::is_trashable(&self.home, path));
                return trashable.then_some(Target::Trash);
            }
            Some(Action::Place(place)) => self.place_path(place),
            _ if self.in_trash() => return None,
            Some(Action::Crumb(depth)) => self.crumbs().into_iter().nth(depth)?.0,
            Some(Action::Row(position))
                if self.shown_at(position).is_some_and(Entry::is_folder) =>
            {
                let folder = self.dir.join(&self.shown_at(position)?.name);
                if paths.contains(&folder) {
                    return None;
                }
                folder
            }
            _ => self.dir.clone(),
        };
        let here = !paths.is_empty()
            && paths
                .iter()
                .all(|path| path.parent() == Some(dir.as_path()));
        (!here && !any_into_itself(paths, &dir)).then_some(Target::Folder(dir))
    }

    /// Drops `paths` on `action`, where [`FilesView::drop_target`] puts
    /// them, as `how` says: moved into a folder or the Trash, so `Ctrl+Z`
    /// takes it back, or copied into a folder; the Trash takes no copies.
    /// Returns whether all of them landed.
    fn drop_on(&mut self, action: Option<Action>, paths: &[PathBuf], how: DropAction) -> bool {
        match (self.drop_target(action, paths), how) {
            (Some(Target::Trash), DropAction::Move) => self.move_to_trash(paths),
            (Some(Target::Folder(dir)), _) => {
                let ready = match action {
                    Some(Action::Place(place)) => self.place_dir(place).is_some(),
                    _ => true,
                };
                ready
                    && match how {
                        DropAction::Move => self.move_to(paths, &dir),
                        DropAction::Copy => self.copy_to(paths, &dir, "copy"),
                    }
            }
            (Some(Target::Trash), DropAction::Copy) | (None, _) => false,
        }
    }

    /// The point `at` in the window on the list's content, where the rows
    /// are, scrolled with them.
    fn on_content(&self, (x, y): (i32, i32)) -> (i32, i32) {
        let list = self.layout().list;
        (x - list.x(), y - list.y() + self.scroll.offset())
    }

    /// Starts a marquee at `at` on the list around the rows: with Ctrl it
    /// adds to the selection, else it starts a new one.
    fn start_marquee(&mut self, at: (i32, i32), modifiers: u32) {
        let base = if modifiers & CONTROL == 0 {
            self.clear_selection();
            HashSet::new()
        } else {
            self.selected.clone()
        };
        let from = self.on_content(at);
        self.marquee = Some(Marquee {
            from,
            to: from,
            base,
        });
    }

    /// Takes the marquee to `at`: selects what it started with and the
    /// rows it crosses, the anchor at the first crossed from where it
    /// started and the cursor at the last, so `Enter` and `F2` act on
    /// them.
    fn drag_marquee(&mut self, at: (i32, i32)) {
        let to = self.on_content(at);
        let Some(marquee) = &mut self.marquee else {
            return;
        };
        marquee.to = to;
        let rect = marquee.rect();
        let downward = marquee.to.1 >= marquee.from.1;
        let mut selected = marquee.base.clone();
        let layout = self.layout();
        let mut crossed: Vec<OsString> = (0..self.shown.len())
            .filter(|&position| layout.row(position, 0).intersect(rect).is_some())
            .filter_map(|position| self.shown_at(position).map(|entry| entry.name.clone()))
            .collect();
        if !downward {
            crossed.reverse();
        }
        selected.extend(crossed.iter().cloned());
        self.selected = selected;
        if let (Some(first), Some(last)) = (crossed.first(), crossed.last()) {
            self.anchor = Some(first.clone());
            self.cursor = Some(last.clone());
        }
    }

    /// Ends a press at `x`, `y`: a button pressed acts if the pointer is
    /// still on it, a drag drops its rows there, and a press on rows that
    /// never moved selects its row alone if it kept several.
    fn release(&mut self, (x, y): (i32, i32)) -> bool {
        if let Some(pressed) = self.pressed.take() {
            if self.hit_at(x, y) == Some(pressed) {
                self.activate(pressed, (x, y));
            }
            return true;
        }
        if self.marquee.take().is_some() {
            return true;
        }
        let Some(drag) = self.drag.take() else {
            return false;
        };
        if drag.moving {
            self.drop_on(self.hit_at(x, y), &drag.paths, DropAction::Move);
            true
        } else if let Some(name) = drag.collapse {
            self.click_row(name, (x, y), 0);
            true
        } else {
            false
        }
    }

    /// A press at `at` on the row of `name`: Ctrl toggles it, Shift
    /// selects up to it from the anchor, and a second plain press soon
    /// after, close by, opens it.
    fn click_row(&mut self, name: OsString, at: (i32, i32), modifiers: u32) {
        if modifiers & SHIFT != 0 {
            if let Some(position) = self.position(&name) {
                self.select_to(position);
            }
        } else if modifiers & CONTROL != 0 {
            if !self.selected.remove(&name) {
                self.selected.insert(name.clone());
            }
            self.anchor = Some(name.clone());
            self.cursor = Some(name);
        } else {
            let now = Instant::now();
            let double = self.last_press.take().is_some_and(|(last, (x, y), when)| {
                last == name
                    && now.saturating_duration_since(when) < DOUBLE_CLICK
                    && (at.0 - x).abs().max((at.1 - y).abs()) <= DOUBLE_CLICK_SLOP
            });
            self.select_only(&name);
            if double {
                self.open(Some(name));
            } else {
                self.last_press = Some((name, at, now));
            }
        }
    }

    /// A right click at `at`: a row's menu, or the list's.
    fn context_menu(&mut self, at: (i32, i32)) {
        if let Some(layout) = self.properties_layout() {
            if !layout.card.contains(at.0, at.1) {
                self.properties = None;
            }
            return;
        }
        self.menu = None;
        self.drag = None;
        self.marquee = None;
        self.path = None;
        let hovered = self.hovered();
        let row = self.row_name(hovered);
        self.commit_rename();
        self.focus = Focus::List;
        if let Some(name) = row {
            if !self.selected.contains(&name) {
                self.select_only(&name);
            }
            let handlers = self.handlers(&name);
            self.menu = Some(self.item_menu(at, name, handlers));
        } else if matches!(hovered, Some(Action::Background | Action::RenameField)) {
            self.clear_selection();
            self.menu = Some(self.background_menu(at));
        } else if hovered == Some(Action::Place(Place::Trash)) {
            self.menu = Some(self.trash_menu(at));
        }
    }

    /// A key went down with `modifiers` held: returns whether the window
    /// must be drawn again.
    fn key_down(&mut self, key: u32, modifiers: u32) -> bool {
        // `Escape` lets go of a button held, which then doesn't act.
        if key == KEY_ESC && self.pressed.take().is_some() {
            return true;
        }
        if self.properties.is_some() {
            return self.properties_key(key);
        }
        if self.menu.is_some() {
            return self.menu_key(key);
        }
        // In a field, Ctrl+V pastes text there (`on_paste`), not files.
        let paste = key == KEY_V && modifiers & CONTROL != 0;
        if self.rename.is_some() {
            return !paste && self.rename_key(key, modifiers);
        }
        if key == KEY_L && modifiers & (CONTROL | SHIFT | ALT) == CONTROL {
            self.open_path_bar();
            return true;
        }
        if self.path.is_some() {
            return !paste && self.path_key(key, modifiers);
        }
        if self.focus == Focus::Search {
            if paste {
                return false;
            }
            if self.search_key(key, modifiers) {
                return true;
            }
        }
        self.list_key(key, modifiers)
    }

    /// A key while a menu is open: the arrows move through its items,
    /// `Enter` picks one and `Escape` closes it. On `Open with`, the right
    /// arrow or `Enter` opens its submenu, where the keys go until the
    /// left arrow shuts it.
    fn menu_key(&mut self, key: u32) -> bool {
        if self.menu.is_none() {
            return false;
        }
        self.aim.reset();
        let Some(menu) = &mut self.menu else {
            return false;
        };
        let down = key == KEY_DOWN;
        let submenu_height = menu.submenu.map(Rect::height);
        if let Some(open_with) = menu
            .open_with
            .as_mut()
            .filter(|open_with| open_with.is_focused())
        {
            match key {
                KEY_ESC => self.menu = None,
                KEY_LEFT => open_with.close(),
                KEY_DOWN | KEY_UP => {
                    open_with.step(down);
                    if let Some(height) = submenu_height {
                        open_with.keep_hovered_in_view(height);
                    }
                }
                KEY_ENTER | KEY_KPENTER => {
                    if let Some(index) = open_with.hovered() {
                        self.choose_open_with(index);
                    }
                }
                _ => return false,
            }
            return true;
        }
        let items: Vec<usize> = menu.items().collect();
        let on_open_with = menu.highlight.is_some_and(|index| menu.is_open_with(index));
        match key {
            KEY_ESC => self.menu = None,
            KEY_DOWN | KEY_UP => {
                menu.highlight = menu_step(&items, menu.highlight, down);
                if let Some(open_with) = &mut menu.open_with {
                    open_with.close();
                }
            }
            KEY_RIGHT if on_open_with => {
                if let Some(open_with) = &mut menu.open_with {
                    open_with.open(true);
                }
            }
            KEY_ENTER | KEY_KPENTER => {
                if let Some(highlight) = menu.highlight {
                    self.run_menu(highlight, true);
                }
            }
            _ => return false,
        }
        true
    }

    /// A key while the Properties card shows: `Escape` and `Enter` dismiss
    /// it, and no other reaches anything beneath.
    fn properties_key(&mut self, key: u32) -> bool {
        let close = matches!(key, KEY_ESC | KEY_ENTER | KEY_KPENTER);
        if close {
            self.properties = None;
        }
        close
    }

    /// A key for the path field: `Enter` goes to the folder typed and
    /// `Escape` gives it up for the breadcrumbs; the rest edit it.
    fn path_key(&mut self, key: u32, modifiers: u32) -> bool {
        match key {
            KEY_ENTER | KEY_KPENTER => self.go_to_typed(),
            KEY_ESC => self.path = None,
            _ => {
                return self
                    .path
                    .as_mut()
                    .is_some_and(|field| field.edit(key, modifiers));
            }
        }
        true
    }

    fn rename_key(&mut self, key: u32, modifiers: u32) -> bool {
        match key {
            KEY_ENTER | KEY_KPENTER => self.commit_rename(),
            KEY_ESC => self.rename = None,
            _ => {
                return self
                    .rename
                    .as_mut()
                    .is_some_and(|rename| rename.field.edit(key, modifiers));
            }
        }
        true
    }

    /// A key for the search field; keys it doesn't take go to the list.
    fn search_key(&mut self, key: u32, modifiers: u32) -> bool {
        match key {
            KEY_ESC if self.search.text().is_empty() => self.focus = Focus::List,
            KEY_ESC => {
                self.search.clear();
                self.filter();
            }
            KEY_ENTER | KEY_KPENTER | KEY_DOWN | KEY_TAB => {
                self.focus = Focus::List;
                if self.selected.is_empty()
                    && let Some(first) = self.shown_at(0).map(|entry| entry.name.clone())
                {
                    self.select_only(&first);
                }
            }
            _ if self.search.edit(key, modifiers) => self.filter(),
            _ => return false,
        }
        true
    }

    fn list_key(&mut self, key: u32, modifiers: u32) -> bool {
        let (ctrl, shift, alt) = (
            modifiers & CONTROL != 0,
            modifiers & SHIFT != 0,
            modifiers & ALT != 0,
        );
        let trash = self.in_trash();
        match key {
            KEY_UP if alt => self.go_up(),
            KEY_LEFT if alt => self.go_back(),
            KEY_RIGHT if alt => self.go_forward(),
            KEY_UP | KEY_DOWN | KEY_HOME | KEY_END | KEY_PAGEUP | KEY_PAGEDOWN if !ctrl => {
                self.step(key, shift);
            }
            KEY_ENTER | KEY_KPENTER if alt && !ctrl && !shift => self.show_properties(None),
            KEY_ENTER | KEY_KPENTER => self.open(None),
            KEY_SPACE if !trash && !ctrl && !alt && self.focus == Focus::List => self.preview(),
            KEY_BACKSPACE => self.go_up(),
            KEY_F2 if !trash => {
                if let [name] = self.targets().as_slice() {
                    self.start_rename(&name.clone());
                }
            }
            KEY_DELETE if shift || trash => self.delete(&self.targets()),
            KEY_DELETE => {
                self.move_to_trash(&self.target_paths());
            }
            KEY_Z if ctrl => self.undo(),
            KEY_A if ctrl => {
                self.selected = self.shown_names().collect();
                if self.cursor.is_none() {
                    self.cursor = self.shown_at(0).map(|entry| entry.name.clone());
                }
            }
            KEY_ESC if self.drag.is_some() => self.drag = None,
            KEY_ESC if self.marquee.is_some() => self.marquee = None,
            KEY_ESC if !self.search.text().is_empty() => {
                self.search.clear();
                self.filter();
            }
            KEY_ESC => self.clear_selection(),
            KEY_C if ctrl && shift => self.copy_paths(),
            KEY_C if ctrl => self.set_clipboard(false),
            KEY_X if ctrl && !trash => self.set_clipboard(true),
            KEY_F if ctrl => {
                self.focus = Focus::Search;
                self.search.select_all();
            }
            KEY_H if ctrl => self.toggle_hidden(),
            KEY_N if ctrl && shift && !trash => self.create_folder(),
            KEY_F5 => self.refresh(),
            KEY_R if ctrl => self.refresh(),
            KEY_TAB => self.focus = Focus::Search,
            _ => return false,
        }
        true
    }

    /// Moves the cursor for an arrow, Home, End or a page key, selecting
    /// from the anchor with `extend`.
    fn step(&mut self, key: u32, extend: bool) {
        let last = self.shown.len().saturating_sub(1);
        if self.shown.is_empty() {
            return;
        }
        let page = usize::try_from(self.layout().list.height() / ROW - 1)
            .unwrap_or(1)
            .max(1);
        let current = self.cursor.as_deref().and_then(|name| self.position(name));
        let target = match (key, current) {
            (KEY_DOWN, None) | (KEY_HOME, _) => 0,
            (KEY_UP, None) | (KEY_END, _) => last,
            (KEY_DOWN, Some(at)) => (at + 1).min(last),
            (KEY_UP, Some(at)) => at.saturating_sub(1),
            (KEY_PAGEDOWN, at) => (at.unwrap_or(0) + page).min(last),
            (_, at) => at.unwrap_or(0).saturating_sub(page),
        };
        if extend {
            self.select_to(target);
        } else if let Some(name) = self.shown_at(target).map(|entry| entry.name.clone()) {
            self.select_only(&name);
        }
        self.keyboard = true;
        self.reveal_row(target);
    }
}

/// Which way a navigation moves through the history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum History {
    Push,
    Back,
    Forward,
}

/// What failed, by name.
type Failures = Vec<(String, io::Error)>;
/// What an operation made, and what failed.
type Outcome = (Vec<PathBuf>, Failures);
/// Items moved, each from where it was to where it went.
type Moves = Vec<(PathBuf, PathBuf)>;

/// Whether any of `paths` is a folder `dir` is, or is in.
fn any_into_itself(paths: &[PathBuf], dir: &Path) -> bool {
    paths.iter().any(|path| {
        std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
            && super::is_into_itself(path, dir)
    })
}

/// Moves each of `paths` into `dir`, skipping those already in it: each
/// moved from where it was to where it went, and what failed, by name.
fn move_all(paths: &[PathBuf], dir: &Path) -> (Moves, Failures) {
    let mut outcome = (Vec::new(), Vec::new());
    for path in paths.iter().filter(|path| path.parent() != Some(dir)) {
        match move_into(path, dir) {
            Ok(to) => outcome.0.push((path.clone(), to)),
            Err(error) => outcome.1.push((label(path), error)),
        }
    }
    outcome
}

fn collect<'a>(results: impl Iterator<Item = (&'a PathBuf, io::Result<PathBuf>)>) -> Outcome {
    let mut outcome: Outcome = (Vec::new(), Vec::new());
    for (path, result) in results {
        match result {
            Ok(made) => outcome.0.push(made),
            Err(error) => outcome.1.push((label(path), error)),
        }
    }
    outcome
}

/// The notice for what failed to `verb`, if anything did.
fn failed(verb: &str, failures: &[(String, io::Error)]) -> Option<String> {
    match failures {
        [] => None,
        [(name, error)] => Some(format!("Couldn't {verb} \"{name}\": {}.", error.kind())),
        [(_, error), ..] => Some(format!(
            "Couldn't {verb} {} items: {}.",
            failures.len(),
            error.kind()
        )),
    }
}

impl AppView for FilesView {
    const MIN_SIZE: (i32, i32) = (640, 360);

    fn title(&self) -> &'static str {
        "Files"
    }

    fn app_id(&self) -> &'static str {
        "hotseat-files"
    }

    fn font(&self) -> Option<&str> {
        self.style.font.as_deref()
    }

    fn render(&mut self, pixmap: &mut Pixmap, labels: &mut LabelCache, width: u32, height: u32) {
        self.size = (
            i32::try_from(width).unwrap_or(i32::MAX),
            i32::try_from(height).unwrap_or(i32::MAX),
        );
        self.now = Instant::now();
        if let Some(at) = self.aim.take_expired(self.now) {
            let hovered = self.hit_at(at.0, at.1);
            if let Some(menu) = &mut self.menu {
                let on = menu.on(at, hovered);
                menu.hover(on);
            }
        }
        self.clamp_scroll();
        self.scroll.advance(self.now);
        self.draw(pixmap, labels, self.now);
    }

    fn on_pointer(&mut self, event: PointerEvent) -> bool {
        match event {
            PointerEvent::Motion { x, y } => {
                let before = self.hovered();
                self.pointer = Some((x, y));
                let hovered = self.hovered();
                let lit = self.hover_menu((x, y), hovered, Instant::now());
                let marquee = self.marquee.is_some();
                self.drag_marquee((x, y));
                let dragging = self.drag.as_mut().is_some_and(|drag| {
                    let far = (x - drag.from.0).abs().max((y - drag.from.1).abs());
                    drag.moving |= far > DRAG_THRESHOLD;
                    drag.moving
                });
                let outside = x < 0 || y < 0 || x >= self.size.0 || y >= self.size.1;
                if dragging
                    && outside
                    && let Some(drag) = self.drag.take()
                {
                    // On, out of the window: the compositor carries it.
                    self.requests.push_back(Request::Drag(drag.paths));
                }
                let hid = self.tooltip.hover(self.tooltip_target(), Instant::now());
                lit || marquee || dragging || hovered != before || hid
            }
            PointerEvent::Leave => {
                // Held, the pointer leaves only once the press is over: a
                // button pressed is let go without acting.
                self.aim.reset();
                let hid = self.tooltip.hover(None, Instant::now());
                let dragged = self.drag.take().is_some();
                let marquee = self.marquee.take().is_some();
                let pressed = self.pressed.take().is_some();
                self.pointer.take().is_some() || dragged || marquee || pressed || hid
            }
            PointerEvent::Press { x, y, modifiers } => {
                self.pointer = Some((x, y));
                self.keyboard = false;
                self.tooltip.cancel();
                self.press((x, y), modifiers);
                true
            }
            PointerEvent::Release { x, y } => {
                self.pointer = Some((x, y));
                self.release((x, y))
            }
            PointerEvent::Menu { x, y } => {
                self.pointer = Some((x, y));
                self.keyboard = false;
                self.tooltip.cancel();
                self.pressed = None;
                self.context_menu((x, y));
                true
            }
        }
    }

    fn on_scroll(&mut self, x: i32, y: i32, (_, delta): (f32, f32), smooth: bool) -> bool {
        if delta == 0.0 {
            return false;
        }
        if let Some(menu) = &mut self.menu {
            let Some(submenu) = menu.submenu.filter(|submenu| submenu.contains(x, y)) else {
                return false;
            };
            #[expect(
                clippy::cast_possible_truncation,
                reason = "float to int casts saturate, and a wheel step is small"
            )]
            let delta = delta.round() as i32;
            return menu
                .open_with
                .as_mut()
                .is_some_and(|open_with| open_with.scroll(delta, submenu.height()));
        }
        let target = (self.scroll.target() + delta).clamp(0.0, self.max_scroll());
        self.scroll.scroll(target, Instant::now(), smooth)
    }

    fn on_key(&mut self, key: u32, pressed: bool, modifiers: u32) -> bool {
        if !pressed {
            return false;
        }
        // A tooltip put away is drawn away, without the key counting as
        // taken: one the view leaves, such as Ctrl+V, still reaches the
        // window.
        if self.tooltip.cancel() {
            self.requests.push_back(Request::Redraw);
        }
        self.key_down(key, modifiers)
    }

    fn on_paste(&mut self, text: &str) -> bool {
        if self.menu.is_some() || self.properties.is_some() {
            return false;
        }
        if let Some(rename) = &mut self.rename {
            return rename.field.insert(text);
        }
        if let Some(field) = &mut self.path {
            return field.insert(text);
        }
        if self.focus == Focus::Search && self.search.insert(text) {
            self.filter();
            return true;
        }
        false
    }

    fn on_resize(&mut self, width: u32, height: u32) {
        self.size = (
            i32::try_from(width).unwrap_or(i32::MAX),
            i32::try_from(height).unwrap_or(i32::MAX),
        );
        self.clamp_scroll();
    }

    fn on_focus(&mut self, focused: bool) -> bool {
        self.focused = focused;
        if focused {
            self.refresh_info();
            self.refresh();
        } else {
            self.menu = None;
            self.path = None;
            self.drag = None;
            self.marquee = None;
            self.pressed = None;
            self.tooltip.hover(None, Instant::now());
        }
        true
    }

    fn on_configure(&mut self) -> bool {
        self.refresh_info()
    }

    fn on_paste_files(&mut self, cut: bool, paths: Vec<PathBuf>) -> bool {
        if self.menu.is_some() || self.properties.is_some() {
            return false;
        }
        // In a field, files paste as their paths.
        if self.rename.is_some() || self.path.is_some() || self.focus == Focus::Search {
            let text: Vec<_> = paths.iter().map(|path| path.to_string_lossy()).collect();
            return self.on_paste(&text.join("\n"));
        }
        if self.in_trash() {
            return false;
        }
        self.paste(cut, &paths);
        true
    }

    fn on_clipboard(&mut self, files: bool, own: bool) -> bool {
        let next = match &self.clipboard {
            Clipboard::Own { .. } if own => return false,
            _ if files => Clipboard::Files,
            _ => Clipboard::NoFiles,
        };
        let changed = next != self.clipboard;
        self.clipboard = next;
        changed
    }

    fn take_request(&mut self) -> Option<Request> {
        self.requests.pop_front()
    }

    fn cursor(&self) -> &'static str {
        if let Some(drag) = &self.drag {
            return match (drag.moving, self.drop_target(self.hovered(), &drag.paths)) {
                (false, _) => "grab",
                (true, Some(_)) => "grabbing",
                (true, None) => "no-drop",
            };
        }
        let hovered = self.hovered();
        let hovered = match &self.menu {
            Some(menu) => self.pointer.and_then(|at| menu.on(at, hovered)),
            None => hovered,
        };
        match hovered {
            None | Some(Action::Row(_) | Action::Background) => "default",
            Some(Action::SearchField | Action::RenameField | Action::PathField) => "text",
            Some(_) => "pointer",
        }
    }

    fn animating(&self) -> bool {
        self.scroll.is_active() || self.menu_shown.is_active(self.now) || self.aim.is_holding()
    }

    fn deadline(&self) -> Option<Instant> {
        self.tooltip
            .deadline()
            .into_iter()
            .chain(self.watch.due())
            .min()
    }

    fn on_deadline(&mut self, now: Instant) -> bool {
        let changed = self.watch.take_due(now);
        if changed {
            self.refresh();
        }
        self.tooltip.wake(now) || changed
    }

    fn watch_fd(&self) -> Option<BorrowedFd<'_>> {
        self.watch.fd()
    }

    fn on_watch(&mut self) -> bool {
        // Shown once the burst settles, at the watch's deadline.
        self.watch.drain();
        false
    }

    fn finish_animations(&mut self) {
        self.aim.reset();
        self.scroll.jump_to(self.scroll.target());
        self.menu_shown = Tween::settled(if self.menu.is_some() { 1.0 } else { 0.0 });
        if self.menu.is_none() {
            self.drawn_menu = None;
        }
    }

    fn on_drag_motion(&mut self, x: i32, y: i32, paths: &[PathBuf]) -> bool {
        let over = Some(((x, y), paths.to_vec()));
        let moved = self.drag_over != over;
        self.drag_over = over;
        moved
    }

    /// Lists the folder again too: rows dragged out may have moved.
    fn on_drag_leave(&mut self) -> bool {
        self.drag_over = None;
        self.refresh();
        true
    }

    fn on_drop(&mut self, x: i32, y: i32, paths: Vec<PathBuf>, action: DropAction) -> bool {
        self.drag_over = None;
        self.drop_on(self.hit_at(x, y), &paths, action)
    }

    fn on_too_many_files(&mut self) -> bool {
        self.notice = Some(format!("Couldn't take these files: {TOO_MANY}."));
        true
    }
}

// ---- Drawing --------------------------------------------------------------------

impl FilesView {
    /// Draws the window, from the back: the sheet, the sidebar, the bars,
    /// the list, the sheet's edge and the menu over all.
    fn draw(&mut self, pixmap: &mut Pixmap, labels: &mut LabelCache, now: Instant) {
        let palette = self.style.palette;
        let layout = self.layout();
        let pane = pane::begin(pixmap, &palette, (self.size, labels.scale()), true);
        let mut hits = std::mem::take(&mut self.hits);
        hits.clear();
        // Nothing under an open menu or the Properties card lights up.
        let pointer = if self.menu.is_some() || self.properties.is_some() {
            None
        } else {
            self.pointer
        };
        let window = Rect::new_clamped(0, 0, self.size.0, self.size.1);
        {
            let mut ui = Ui::new(pixmap, labels, palette, (0, 0), window, pointer, &mut hits)
                .with_pressed(self.pressed);
            self.sidebar(&mut ui, pane.sidebar.map_or(0, Rect::width));
        }
        {
            let mut ui = Ui::new(
                pixmap,
                labels,
                palette,
                (0, 0),
                pane.sheet,
                pointer,
                &mut hits,
            )
            .with_pressed(self.pressed);
            self.toolbar(&mut ui, &layout);
            if let Some(notice) = &self.notice {
                let sheet = layout.sheet;
                let rect = Rect::new_clamped(
                    sheet.x() + LIST_INSET,
                    TOOLBAR_HEIGHT + LIST_INSET,
                    sheet.width() - 2 * LIST_INSET,
                    NOTICE_HEIGHT,
                );
                ui.notice(rect, notice, Some(Action::DismissNotice));
            }
            self.header(&mut ui, &layout);
            self.status(&mut ui, &layout);
        }
        // The list's own layer, in the pixmap's pixels.
        let shown = layout.list.scale(labels.scale());
        let mut layer = self
            .layer
            .take()
            .filter(|layer| {
                (draw::pixmap_width(layer), draw::pixmap_height(layer))
                    == (shown.width(), shown.height())
            })
            .or_else(|| {
                let side = |pixels: i32| u32::try_from(pixels).unwrap_or(1);
                Pixmap::new(side(shown.width()), side(shown.height()))
            });
        if let Some(layer) = &mut layer {
            layer.fill(Color::TRANSPARENT);
            let origin = (layout.list.x(), layout.list.y());
            let mut ui = Ui::new(
                layer,
                labels,
                palette,
                origin,
                layout.list,
                pointer,
                &mut hits,
            );
            self.list(&mut ui, &layout);
            if let Some(marquee) = &self.marquee {
                let rect = marquee.rect().translate(0, -self.scroll.offset());
                let transform = ui.transform();
                draw_marquee(ui.pixmap(), rect, palette.accent, transform);
            }
            draw::blit(pixmap, ui.pixmap(), shown.x(), shown.y());
        }
        self.layer = layer;
        let transform = {
            let mut ui = Ui::new(
                pixmap,
                labels,
                palette,
                (0, 0),
                pane.sheet,
                pointer,
                &mut hits,
            );
            pane.end_in(
                &mut ui,
                layout.list,
                self.scroll.offset(),
                self.content_height(),
            );
            ui.transform()
        };
        self.drop_ring(pixmap, &hits, transform);
        self.draw_ghost(pixmap, labels);
        self.draw_menu_faded(pixmap, labels, &mut hits, now);
        self.draw_properties(pixmap, labels, &mut hits);
        self.draw_tooltip(pixmap, labels, &hits);
        self.hits = hits;
    }

    /// The Properties card showing, over the whole window, its Close
    /// button among the click targets `hits`.
    fn draw_properties(
        &self,
        pixmap: &mut Pixmap,
        labels: &mut LabelCache,
        hits: &mut Vec<(Rect, Action)>,
    ) {
        let (Some(properties), Some(layout)) = (&self.properties, self.properties_layout()) else {
            return;
        };
        let window = Rect::new_clamped(0, 0, self.size.0, self.size.1);
        let mut ui = Ui::new(
            pixmap,
            labels,
            self.style.palette,
            (0, 0),
            window,
            self.pointer,
            hits,
        );
        ui.properties_card(layout, &properties.rows(), Action::CloseProperties);
    }

    /// The tooltip showing, under its button among the click targets
    /// `hits`, over everything and inside the window.
    fn draw_tooltip(&self, pixmap: &mut Pixmap, labels: &mut LabelCache, hits: &[(Rect, Action)]) {
        let shown = self
            .tooltip
            .shown()
            .filter(|_| self.menu.is_none() && self.properties.is_none());
        let Some(action) = shown else {
            return;
        };
        let anchor = hits.iter().find(|&&(_, hit)| hit == action);
        let (Some(text), Some(&(anchor, _))) = (self.tooltip_text(action), anchor) else {
            return;
        };
        let window = Rect::new_clamped(0, 0, self.size.0, self.size.1);
        let mut none: Vec<(Rect, Action)> = Vec::new();
        let mut ui = Ui::new(
            pixmap,
            labels,
            self.style.palette,
            (0, 0),
            window,
            None,
            &mut none,
        );
        ui.tooltip(text, anchor, window);
    }

    /// Draws the menu, fading in and rising [`MENU_RISE`] pixels into
    /// place as it opens and fading out where it was once it closes; only
    /// the open menu takes clicks.
    fn draw_menu_faded(
        &mut self,
        pixmap: &mut Pixmap,
        labels: &mut LabelCache,
        hits: &mut Vec<(Rect, Action)>,
        now: Instant,
    ) {
        let target = if self.menu.is_some() { 1.0 } else { 0.0 };
        self.menu_shown.retarget(target, now, FAST);
        let shown = self.menu_shown.value(now);
        if let Some(menu) = &self.menu {
            self.drawn_menu = Some(menu.clone());
        } else if shown <= 0.0 {
            self.drawn_menu = None;
        }
        let Some(mut menu) = self.drawn_menu.take() else {
            self.menu_layer = None;
            return;
        };
        let palette = self.style.palette;
        let window = Rect::new_clamped(0, 0, self.size.0, self.size.1);
        let mut faded = Vec::new();
        let hits = if self.menu.is_some() {
            hits
        } else {
            &mut faded
        };
        // Fading, it is drawn on its own layer, reused frame to frame and
        // let go once it settles.
        let size = (pixmap.width(), pixmap.height());
        let mut layer = self
            .menu_layer
            .take()
            .filter(|layer| shown < 1.0 && (layer.width(), layer.height()) == size)
            .or_else(|| (shown < 1.0).then(|| Pixmap::new(size.0, size.1)).flatten());
        if let Some(layer) = &mut layer {
            layer.fill(Color::TRANSPARENT);
        }
        let target = layer.as_mut().unwrap_or(pixmap);
        let mut ui = Ui::new(target, labels, palette, (0, 0), window, self.pointer, hits);
        let (card, submenu) = draw_menu(&mut ui, &menu, self.show_hidden);
        let scale = ui.scale();
        if let Some(layer) = &layer {
            let rise = if self.menu.is_some() {
                to_i32(((1.0 - shown) * to_f32(MENU_RISE)).round())
            } else {
                0
            };
            draw::blit_faded(pixmap, layer, (0, rise * scale), shown);
        }
        self.menu_layer = layer;
        (menu.card, menu.submenu) = (Some(card), submenu);
        if let Some(open) = &mut self.menu {
            (open.card, open.submenu) = (menu.card, menu.submenu);
        }
        self.drawn_menu = Some(menu);
    }

    /// The places, the Trash after a divider under the rest.
    fn sidebar(&self, ui: &mut Ui<'_, Action>, width: i32) {
        let places = Place::ALL.map(|place| (place.glyph(), place.name(), Action::Place(place)));
        let (folders, trash) = places.split_at(Place::FOLDERS);
        let selected = self.selected_place();
        let y = ui.sidebar(width, folders, selected);
        ui.divider(20, y + 3, width - 40);
        let selected = selected.checked_sub(Place::FOLDERS).unwrap_or(usize::MAX);
        ui.sidebar_from(y + 8, width, trash, selected);
    }

    /// The files dragged over the window and where: the window's own
    /// rows on the move, or files dragged in, known or not.
    fn dragged(&self) -> Option<((i32, i32), &[PathBuf])> {
        match (&self.drag, &self.drag_over) {
            (Some(drag), _) if drag.moving => Some((self.pointer?, &drag.paths)),
            (_, Some((at, paths))) => Some((*at, paths)),
            _ => None,
        }
    }

    /// Rings the folder row, place or breadcrumb a drag would drop on,
    /// among the click targets `hits`.
    fn drop_ring(&self, pixmap: &mut Pixmap, hits: &[(Rect, Action)], transform: Transform) {
        let Some(((x, y), paths)) = self.dragged() else {
            return;
        };
        let hit = hits.iter().rev().find(|(rect, _)| rect.contains(x, y));
        if let Some(&(rect, action)) = hit
            && matches!(action, Action::Row(_) | Action::Place(_) | Action::Crumb(_))
            && self.drop_target(Some(action), paths).is_some()
        {
            let (radius, accent) = ([to_f32(CONTROL_RADIUS); 4], self.style.palette.accent);
            draw::stroke_rounded(pixmap, rect, radius, 2.0, accent, transform);
        }
    }

    /// A pill under the pointer naming the files dragged, when they are
    /// known: the one's name, or how many.
    fn draw_ghost(&self, pixmap: &mut Pixmap, labels: &mut LabelCache) {
        let Some(((x, y), paths)) = self.dragged() else {
            return;
        };
        let text = match paths {
            [] => return,
            [path] => path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            _ => items(paths.len()),
        };
        let window = Rect::new_clamped(0, 0, self.size.0, self.size.1);
        let mut none: Vec<(Rect, Action)> = Vec::new();
        let mut ui = Ui::new(
            pixmap,
            labels,
            self.style.palette,
            (0, 0),
            window,
            None,
            &mut none,
        );
        ui.tooltip(&text, Rect::new_clamped(x, y, 1, GHOST_DROP), window);
    }

    fn toolbar(&mut self, ui: &mut Ui<'_, Action>, layout: &Layout) {
        let back = (!self.back.is_empty()).then_some(Action::Back);
        ui.tool_button(layout.back, Glyph::Chevron(Direction::Left), false, back);
        let forward = (!self.forward.is_empty()).then_some(Action::Forward);
        ui.tool_button(
            layout.forward,
            Glyph::Chevron(Direction::Right),
            false,
            forward,
        );
        let up = (self.dir.as_path() != self.root()).then_some(Action::Up);
        ui.tool_button(layout.up, Glyph::Up, false, up);
        if self.in_trash() {
            let mut left = layout.new_folder.right();
            if !self.entries.is_empty() {
                let width = ui.button_width("Empty Trash");
                let button = Rect::new_clamped(left - width, TOOL_TOP, width, TOOL_BUTTON);
                ui.button(button, "Empty Trash", Action::EmptyTrash);
                left = button.x();
            }
            self.path_bar(ui, (layout.crumbs.0, left - GUTTER));
        } else {
            self.path_bar(ui, layout.crumbs);
            let new_folder = Some(Action::NewFolder);
            ui.tool_button(layout.new_folder, Glyph::NewFolder, false, new_folder);
        }
        let hidden = Some(Action::ToggleHidden);
        ui.tool_button(layout.hidden, Glyph::Eye, self.show_hidden, hidden);
        self.search_field(ui, layout.search);
        ui.divider(layout.sheet.x(), TOOLBAR_HEIGHT - 1, layout.sheet.width());
    }

    /// The breadcrumbs in `left..right`, the empty room after them turning
    /// them into the path field when clicked; or that field, while a path
    /// is typed there.
    fn path_bar(&mut self, ui: &mut Ui<'_, Action>, (left, right): (i32, i32)) {
        let room = Rect::new_clamped(left, TOOL_TOP, right - left, TOOL_BUTTON);
        let focused = self.focused;
        let Some(field) = &mut self.path else {
            ui.hit(room, Action::PathBar);
            self.breadcrumbs(ui, (left, right));
            return;
        };
        ui.hit(room, Action::PathField);
        ui.field(room, CONTROL_RADIUS, focused);
        let inner = Rect::new_clamped(
            room.x() + CRUMB_PADDING,
            room.y(),
            room.width() - 2 * CRUMB_PADDING,
            room.height(),
        );
        ui.field_text(inner, field, focused, "");
    }

    /// The folders from the root to `dir`, in `left..right`: as many of the
    /// last as fit after an ellipsis when not all do.
    fn breadcrumbs(&self, ui: &mut Ui<'_, Action>, (left, right): (i32, i32)) {
        let palette = ui.palette;
        let crumbs = self.crumbs();
        let current = crumbs.len() - 1;
        let style = |depth: usize| if depth == current { STRONG } else { BODY };
        let widths: Vec<i32> = crumbs
            .iter()
            .enumerate()
            .map(|(depth, (_, label))| ui.text_width(label, style(depth)) + 2 * CRUMB_PADDING)
            .collect();
        let room = right - left;
        let span = |from: usize| {
            widths[from..].iter().sum::<i32>()
                + CRUMB_SEPARATOR * i32::try_from(current - from).unwrap_or(0)
        };
        let ellipsis = ui.text_width("…", BODY) + 2 * CRUMB_PADDING;
        let center_y = TOOL_TOP + TOOL_BUTTON / 2;
        let mut x = left;
        let first = if span(0) <= room {
            0
        } else if let Some(first) =
            (1..=current).find(|&from| ellipsis + CRUMB_SEPARATOR + span(from) <= room)
        {
            ui.label_centered(
                "…",
                (x + CRUMB_PADDING, center_y),
                BODY,
                palette.text_muted,
                ellipsis,
            );
            x += ellipsis + CRUMB_SEPARATOR;
            ui.glyph(
                Glyph::SmallChevron(Direction::Right),
                (x - CRUMB_SEPARATOR / 2, center_y),
                palette.text_muted,
            );
            first
        } else {
            current
        };
        for (depth, (_, label)) in crumbs.iter().enumerate().skip(first) {
            let width = widths[depth].min(right - x);
            let rect = Rect::new_clamped(x, TOOL_TOP + 2, width, CRUMB_HEIGHT);
            let color = if depth == current {
                palette.text
            } else if ui.hit(rect, Action::Crumb(depth)) {
                ui.fill(rect, to_f32(CONTROL_RADIUS), palette.hover);
                palette.text
            } else {
                palette.text_muted
            };
            let room = width - 2 * CRUMB_PADDING;
            ui.label_centered(
                label,
                (x + CRUMB_PADDING, center_y),
                style(depth),
                color,
                room,
            );
            x += width;
            if depth < current {
                let chevron = (x + CRUMB_SEPARATOR / 2, center_y);
                ui.glyph(
                    Glyph::SmallChevron(Direction::Right),
                    chevron,
                    palette.text_muted,
                );
                x += CRUMB_SEPARATOR;
            }
        }
    }

    fn search_field(&mut self, ui: &mut Ui<'_, Action>, search: Rect) {
        let palette = ui.palette;
        let focused = self.focus == Focus::Search && self.focused;
        ui.hit(search, Action::SearchField);
        ui.field(search, PILL_RADIUS, focused);
        let center_y = search.y() + search.height() / 2;
        ui.glyph(
            Glyph::Search,
            (search.x() + 16, center_y),
            palette.text_muted,
        );
        let empty = self.search.text().is_empty();
        let end = search.right() - if empty { 10 } else { 28 };
        let inner = Rect::new_clamped(
            search.x() + 30,
            search.y(),
            end - search.x() - 30,
            search.height(),
        );
        ui.field_text(inner, &mut self.search, focused, "Search");
        if !empty {
            // Inset 2, so its corners are concentric with the field's.
            let clear = Rect::new_clamped(search.right() - 26, search.y() + 2, 24, 24);
            ui.tool_button(clear, Glyph::Close, false, Some(Action::ClearSearch));
        }
    }

    /// The column header, pinned over the list: each column's label, the
    /// sorted one's with a chevron, clickable to sort.
    fn header(&self, ui: &mut Ui<'_, Action>, layout: &Layout) {
        let palette = ui.palette;
        let top = layout.header;
        let center_y = top + 15;
        let last = layout.columns.len() - 1;
        let content_right = layout.content.0 + layout.content.1;
        for (index, &(column, x, width)) in layout.columns.iter().enumerate() {
            let left = if index == 0 {
                layout.sheet.x() + LIST_INSET
            } else {
                x
            };
            let right = if index == last {
                layout.sheet.right() - LIST_INSET
            } else {
                x + width
            };
            let hovered = ui.hit(
                Rect::new_clamped(left, top, right - left, HEADER_HEIGHT - 1),
                Action::Sort(column),
            );
            let active = self.sort.0 == column;
            let color = if active || hovered {
                palette.text
            } else {
                palette.text_muted
            };
            let text = match column {
                Column::Name => "Name",
                Column::Modified => "Modified",
                Column::Type => "Type",
                Column::Size => "Size",
            };
            let text_width = ui.text_width(text, CAPTION_STRONG);
            let (label_x, chevron_x) = if column == Column::Size {
                (content_right - text_width, content_right - text_width - 7)
            } else {
                (x, x + text_width + 7)
            };
            ui.label_centered(text, (label_x, center_y), CAPTION_STRONG, color, text_width);
            if active {
                let direction = if self.sort.1 {
                    Direction::Down
                } else {
                    Direction::Up
                };
                ui.glyph(Glyph::SmallChevron(direction), (chevron_x, center_y), color);
            }
        }
        ui.divider(
            layout.sheet.x(),
            top + HEADER_HEIGHT - 1,
            layout.sheet.width(),
        );
    }

    /// The status bar: how many items and what is selected on the left,
    /// what is cut or copied and whether hidden files show on the right.
    fn status(&self, ui: &mut Ui<'_, Action>, layout: &Layout) {
        let palette = ui.palette;
        let (sx, sw) = (layout.sheet.x(), layout.sheet.width());
        let height = self.size.1;
        ui.divider(sx, height - STATUS_HEIGHT, sw);
        let center_y = height - STATUS_HEIGHT / 2;
        let shown = self.shown.len();
        let mut left = items(shown);
        if !self.selected.is_empty() {
            left = format!("{} of {left} selected", self.selected.len());
            let bytes: u64 = self
                .selected
                .iter()
                .filter_map(|name| self.entry(name))
                .filter(|entry| !entry.is_folder())
                .filter_map(|entry| entry.size)
                .sum();
            let files = self
                .selected
                .iter()
                .filter_map(|name| self.entry(name))
                .any(|entry| !entry.is_folder());
            if files {
                left = format!("{left} · {}", size_label(bytes));
            }
        }
        let mut right = Vec::new();
        if let Clipboard::Own { cut, paths } = &self.clipboard {
            let verb = if *cut { "cut" } else { "copied" };
            right.push(format!("{} {verb}", items(paths.len())));
        }
        if self.show_hidden {
            right.push("Showing hidden files".to_owned());
        }
        let right = right.join(" · ");
        let right_width = ui.text_width(&right, CAPTION).min(sw - 40);
        let edge = sx + sw - 20;
        ui.label_centered(
            &right,
            (edge - right_width, center_y),
            CAPTION,
            palette.text_muted,
            right_width,
        );
        let room = sw - 40 - right_width - if right.is_empty() { 0 } else { 16 };
        ui.label_centered(
            &left,
            (sx + 20, center_y),
            CAPTION,
            palette.text_muted,
            room,
        );
    }

    /// What the list shows when it shows nothing: its glyph, title and
    /// subtitle.
    fn empty_state(&self) -> Option<(Glyph, &'static str, &'static str)> {
        if !self.shown.is_empty() {
            return None;
        }
        Some(match (self.search.text().is_empty(), self.in_trash()) {
            (false, _) => (
                Glyph::Search,
                "No matching files",
                "Try a different search term.",
            ),
            (true, true) => (
                Glyph::Trash,
                "Trash is empty",
                "Items moved to the Trash show here.",
            ),
            (true, false) => (
                Glyph::Folder,
                "This folder is empty",
                "Drop files here or create a new folder.",
            ),
        })
    }

    /// The list on its own layer: the rows in view, or the empty state.
    fn list(&mut self, ui: &mut Ui<'_, Action>, layout: &Layout) {
        let (width, height) = (layout.list.width(), layout.list.height());
        ui.hit(Rect::new_clamped(0, 0, width, height), Action::Background);
        if let Some((glyph, title, subtitle)) = self.empty_state() {
            empty_state(ui, (width, height), glyph, (title, subtitle));
            return;
        }
        let first = usize::try_from((self.scroll.offset() - LIST_PADDING) / ROW).unwrap_or(0);
        let count = usize::try_from(height / ROW + 2).unwrap_or(0);
        let now = SystemTime::now();
        for position in first..(first + count).min(self.shown.len()) {
            self.row(ui, layout, position, now);
        }
        let Some(rename) = &mut self.rename else {
            return;
        };
        let Some(position) = self
            .shown
            .iter()
            .position(|&index| self.entries[index].name == rename.name)
        else {
            return;
        };
        let row = layout.row(position, self.scroll.offset());
        let content_x = layout.content.0 - layout.list.x();
        let field = Rect::new_clamped(
            content_x + ICON + ICON_GAP - 6,
            row.y() + (ROW - FIELD_HEIGHT) / 2,
            layout.name_width() - 24,
            FIELD_HEIGHT,
        );
        ui.hit(field, Action::RenameField);
        ui.field(field, CONTROL_RADIUS, true);
        let inner = Rect::new_clamped(field.x() + 6, field.y(), field.width() - 12, FIELD_HEIGHT);
        ui.field_text(inner, &mut rename.field, true, "");
    }

    /// The `position`th row shown, its icon, name and columns.
    fn row(&self, ui: &mut Ui<'_, Action>, layout: &Layout, position: usize, now: SystemTime) {
        let palette = ui.palette;
        let Some(entry) = self.shown_at(position) else {
            return;
        };
        let rect = layout.row(position, self.scroll.offset());
        let hovered = ui.hit(rect, Action::Row(position));
        let selected = |position: Option<usize>| {
            position
                .and_then(|position| self.shown_at(position))
                .is_some_and(|entry| self.selected.contains(&entry.name))
        };
        let path = self.dir.join(&entry.name);
        let cut = self.clipboard.is_cut(&path);
        let fade = |color| fade(color, cut);
        let radius = to_f32(CONTROL_RADIUS);
        if selected(Some(position)) {
            // Selected neighbours merge into one band.
            let above = if selected(position.checked_sub(1)) {
                0.0
            } else {
                radius
            };
            let below = if selected(Some(position + 1)) {
                0.0
            } else {
                radius
            };
            let fill = if self.focused && self.focus == Focus::List {
                with_alpha(palette.accent, SELECTED_ALPHA)
            } else {
                palette.pressed
            };
            let transform = ui.transform();
            draw::fill_rounded(
                ui.pixmap(),
                rect,
                [above, above, below, below],
                fade(fill),
                transform,
            );
        } else if hovered {
            ui.fill(rect, radius, fade(palette.hover));
        }
        self.cells(ui, layout, entry, (rect.y() + ROW / 2, cut), now);
        let ring =
            self.keyboard && self.focus == Focus::List && self.cursor.as_ref() == Some(&entry.name);
        if ring {
            let transform = ui.transform();
            draw::stroke_rounded(
                ui.pixmap(),
                rect,
                [radius; 4],
                2.0,
                palette.accent,
                transform,
            );
        }
    }

    /// A row's icon, name and columns, centered on `center_y`, faded when
    /// the item is `cut`.
    fn cells(
        &self,
        ui: &mut Ui<'_, Action>,
        layout: &Layout,
        entry: &Entry,
        (center_y, cut): (i32, bool),
        now: SystemTime,
    ) {
        let palette = ui.palette;
        let fade = |color| fade(color, cut);
        let content_x = layout.content.0 - layout.list.x();
        if let Some(icon) = &entry.icon {
            let square = Rect::new_clamped(content_x, center_y - ICON / 2, ICON, ICON);
            // Faded by half when cut, as a glyph is.
            ui.app_icon_faded(icon, square, if cut { 0.5 } else { 1.0 });
        } else {
            let glyph_color = if entry.is_folder() {
                palette.accent
            } else {
                palette.text_muted
            };
            let center = (content_x + ICON / 2, center_y);
            ui.glyph(entry.kind.glyph(), center, fade(glyph_color));
        }
        let renaming = self
            .rename
            .as_ref()
            .is_some_and(|rename| rename.name == entry.name);
        if !renaming {
            let room = layout.name_width() - ICON - ICON_GAP - CELL_PADDING;
            ui.label_centered(
                &entry.label,
                (content_x + ICON + ICON_GAP, center_y),
                BODY,
                fade(palette.text),
                room,
            );
        }
        let muted = fade(palette.text_muted);
        for &(column, x, width) in layout.columns.iter().skip(1) {
            let x = x - layout.list.x();
            match column {
                Column::Modified => {
                    let text = entry
                        .modified
                        .map(|modified| modified_label(modified, now))
                        .unwrap_or_default();
                    ui.label_centered(
                        &text,
                        (x, center_y),
                        CAPTION.tabular(),
                        muted,
                        width - CELL_PADDING,
                    );
                }
                Column::Type => {
                    ui.label_centered(
                        &entry.type_label,
                        (x, center_y),
                        CAPTION,
                        muted,
                        width - CELL_PADDING,
                    );
                }
                Column::Size => {
                    let text = entry
                        .size
                        .filter(|_| !entry.is_folder())
                        .map_or_else(|| UNKNOWN_SIZE.to_owned(), size_label);
                    let style = CAPTION.tabular();
                    let room = width - CELL_PADDING;
                    let text_width = ui.text_width(&text, style).min(room);
                    let right = x + width;
                    ui.label_centered(&text, (right - text_width, center_y), style, muted, room);
                }
                Column::Name => {}
            }
        }
    }
}

/// `color`, at half its alpha for an item that is cut.
const fn fade(color: ColorU8, cut: bool) -> ColorU8 {
    if cut {
        with_alpha(color, color.alpha() / 2)
    } else {
        color
    }
}

/// An empty list's chip, title and subtitle, centered in a layer of
/// `size`.
fn empty_state(
    ui: &mut Ui<'_, Action>,
    (width, height): (i32, i32),
    glyph: Glyph,
    (title, subtitle): (&str, &str),
) {
    let palette = ui.palette;
    let top = (height - EMPTY_GROUP) / 2 - EMPTY_LIFT;
    let chip = Rect::new_clamped((width - EMPTY_CHIP) / 2, top, EMPTY_CHIP, EMPTY_CHIP);
    ui.fill(chip, to_f32(CARD_RADIUS), palette.hover);
    let center = (chip.x() + EMPTY_CHIP / 2, chip.y() + EMPTY_CHIP / 2);
    ui.glyph(glyph, center, palette.text_muted);
    let room = width - 48;
    for (text, style, color, center_y) in [
        (title, STRONG, palette.text, chip.bottom() + 12 + 8),
        (
            subtitle,
            CAPTION,
            palette.text_muted,
            chip.bottom() + 12 + 16 + 4 + 8,
        ),
    ] {
        let text_width = ui.text_width(text, style).min(room);
        ui.label_centered(
            text,
            ((width - text_width) / 2, center_y),
            style,
            color,
            room,
        );
    }
}

/// Draws `menu`, and its `Open with` submenu beside it when that is open;
/// returns their cards.
fn draw_menu(ui: &mut Ui<'_, Action>, menu: &Menu, show_hidden: bool) -> (Rect, Option<Rect>) {
    let entries: Vec<MenuEntry<'_, Action>> = menu
        .lines
        .iter()
        .enumerate()
        .map(|(index, line)| match line {
            Line::Item(item) => MenuEntry::Item(MenuItem {
                label: item.label(),
                shortcut: item.shortcut(),
                checked: (*item == Item::ToggleHidden).then_some(show_hidden),
                danger: item.danger(),
                submenu: *item == Item::OpenWith,
                action: Action::Menu(index),
            }),
            Line::Caption(text) => MenuEntry::Caption(text),
            Line::Divider => MenuEntry::Divider,
        })
        .collect();
    let card = ui.menu(menu.at, &entries, menu.highlight);
    let submenu = menu
        .open_with
        .as_ref()
        .filter(|open_with| open_with.is_open())
        .and_then(|open_with| {
            let line = menu
                .lines
                .iter()
                .position(|line| *line == Line::Item(Item::OpenWith))?;
            let trigger = menu_row_rect(card, &menu_heights(&entries), line)?;
            let entries = open_with.entries(Action::Submenu);
            Some(ui.submenu_scrolled(
                card,
                trigger,
                &entries,
                open_with.hovered(),
                open_with.scroll_offset(),
            ))
        });
    (card, submenu)
}
