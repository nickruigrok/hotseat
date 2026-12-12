//! The desktop under the windows: the icons of `Desktop` on a grid from
//! the work area's top-left corner, each in the cell it was put in or the
//! first free one, down then across; selected, marked with a marquee,
//! dragged, opened, renamed in place and deleted with the pointer and the
//! keyboard; and the shell's context menus: the desktop's, its icons', the
//! Start menu's apps' and the taskbar's, whose lines and commands are in
//! [`super::taskbar`]. Where the icons sit and how they are dragged is in
//! [`grid`].

mod grid;

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use hotseat_proto::{MouseButton, TaskbarPosition};

pub use self::grid::{Cell, DragGhost, DropMark, GHOST_EXTENT, SortKey};
use super::{
    DOUBLE_CLICK, Drag, Hit, Hover, SHADOW_EXTENT, ShellAction, WindowId, WindowManager, typed_char,
};
use crate::apps::AppEntry;
use crate::damage::Rect;
use crate::files_app::Properties;
use crate::mime::{self, FileHandler, MimeApps};
use crate::shell::desktop::{DesktopItem, DesktopKind, MAX_PINNED_APPS};
use crate::shell::text::{TextRenderer, TextStyle};
use crate::ui::draw::FOCUS_HALO;
use crate::ui::icons::AppIcon;
use crate::ui::motion::{FAST, RectTween, Tween};
use crate::ui::open_with::{self, Choice, OpenWith, SubmenuAim};
use crate::ui::text_field::TextField;
use crate::ui::tokens::{CARD_INSET, MENU_RISE};
use crate::ui::widgets::{
    MENU_SHADOW_EXTENT, MENU_WIDTH, MenuEntry, MenuItem, MenuLineKind, PropertiesLayout, caret_at,
    menu_card_rect, menu_heights, menu_row_rect, menu_row_rect_scrolled, menu_step, menu_width_by,
    properties_layout, submenu_card_rect,
};
use crate::wayland::keys::{
    CONTROL, KEY_A, KEY_BACKSPACE, KEY_DELETE, KEY_END, KEY_HOME, KEY_LEFT, KEY_RIGHT, SHIFT,
};

/// An icon's tile, the room it takes in the grid: a square pitch with the
/// gap, leaving room for a soft label shadow inside the tile's damage.
pub const DESKTOP_TILE_WIDTH: i32 = 96;
pub const DESKTOP_TILE_HEIGHT: i32 = 96;
/// The grid's distance from the work area's edges, a card's inset, and
/// between tiles.
const DESKTOP_MARGIN: i32 = CARD_INSET;
const DESKTOP_GAP: i32 = 8;
/// The icon, centered near the tile's top.
pub const DESKTOP_ICON: i32 = 40;
pub const DESKTOP_ICON_TOP: i32 = 8;
/// Where the label's first line starts in the tile, clear of the icon's
/// selection plate, and each line's height.
pub const DESKTOP_LABEL_TOP: i32 = 57;
pub const DESKTOP_LINE: i32 = 16;
/// The labels' style: semibold so white text stays smooth and easy to read
/// over any wallpaper; names are edited in it too.
pub const DESKTOP_LABEL: TextStyle = TextStyle::new(12.5, 600);
/// The box a name is edited in, centered on the label's first line, inset
/// from its tile's sides so its focus halo stays inside the tile, and its
/// text's inset from its sides, as Files' rename box.
const RENAME_HEIGHT: i32 = 24;
const RENAME_INSET: i32 = FOCUS_HALO;
pub const RENAME_PADDING: i32 = 6;
/// How far the name box sits below the label's line, clear of the icon's
/// selection plate.
const RENAME_DROP: i32 = 2;

/// The desktop's own state in the window manager.
#[derive(Debug)]
pub(super) struct Desktop {
    /// The folder shown, once the compositor has one.
    dir: Option<PathBuf>,
    items: Vec<DesktopItem>,
    /// Each icon's cell, by its index in `items`: its slot when that is
    /// free and on screen, or else the first free cell.
    cells: Vec<Cell>,
    /// Where each icon was put, by file name: where the person arranged
    /// it, or the first free cell when it appeared. A slot below the
    /// screen's last row is kept while the icon shows elsewhere.
    slots: HashMap<String, Cell>,
    /// Whether the person arranged the icons since the slots were saved.
    arranged: bool,
    /// Icons gliding into their cells, by file name.
    glides: Vec<(String, RectTween)>,
    /// The selected icons, by file name, so they stay selected when the
    /// folder is listed again.
    selected: HashSet<String>,
    /// Where `Shift` selects from and the arrow keys move from: the icon
    /// last clicked or moved to.
    anchor: Option<String>,
    /// Where a drag over the desktop would drop now.
    drop: Option<DropMark>,
    /// Whether the clipboard holds files, which `Paste` puts here.
    clipboard_files: bool,
    /// The icons cut to the clipboard, by file name: they draw faded until
    /// pasted, or the clipboard holds something else.
    cut: HashSet<String>,
    rename: Option<Rename>,
    menu: Option<ContextMenu>,
    /// The Properties card showing, over everything until dismissed.
    properties: Option<Properties>,
    /// The menu just closed, kept only while it fades out, and how shown
    /// the menu is, from 0 to 1.
    closing_menu: Option<ContextMenu>,
    menu_shown: Tween,
    /// The pointer on its way to the open submenu.
    aim: SubmenuAim,
    /// What menus' and names' text is measured with.
    text: MenuText,
    /// The first column of icons currently shown on screen.
    scroll_column: usize,
    /// The last press on an icon, for a double click.
    last_click: Option<(Instant, usize)>,
    /// Whether the desktop has the keyboard rather than a window.
    pub(super) focused: bool,
    /// Renames committed by presses elsewhere, which still carry out their
    /// own actions.
    deferred: VecDeque<ShellAction>,
    /// Every app, `NoDisplay` ones too, and what opens which file: who
    /// opens a file, and whose icon its page shows.
    handlers: Vec<AppEntry>,
    mime_apps: MimeApps,
    /// The icon each file's page shows, by its index in `items`: its
    /// default app's, when that isn't the browser.
    handler_icons: Vec<Option<AppIcon>>,
}

impl Default for Desktop {
    fn default() -> Self {
        Self {
            dir: None,
            items: Vec::new(),
            cells: Vec::new(),
            slots: HashMap::new(),
            arranged: false,
            glides: Vec::new(),
            selected: HashSet::new(),
            anchor: None,
            drop: None,
            clipboard_files: false,
            cut: HashSet::new(),
            rename: None,
            menu: None,
            properties: None,
            closing_menu: None,
            menu_shown: Tween::settled(0.0),
            aim: SubmenuAim::default(),
            text: MenuText::Unloaded,
            scroll_column: 0,
            last_click: None,
            focused: false,
            deferred: VecDeque::new(),
            handlers: Vec::new(),
            mime_apps: MimeApps::default(),
            handler_icons: Vec::new(),
        }
    }
}

impl Desktop {
    /// Forgets the context menu, as the screen it was on changed.
    pub(super) fn menu_closed(&mut self) {
        self.menu = None;
        self.closing_menu = None;
        self.menu_shown = Tween::settled(0.0);
        self.aim.reset();
    }
}

/// A name being edited in place.
#[derive(Debug)]
struct Rename {
    name: String,
    field: TextField,
}

/// What a context menu item does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuCommand {
    /// Makes a folder on the desktop.
    NewFolder,
    /// Makes an empty text file on the desktop.
    NewTextFile,
    /// Opens a terminal in the desktop's folder or the folder icon.
    OpenInTerminal,
    /// Shows the icon's Properties card.
    Properties,
    /// Shows the orders the icons sort in, in a submenu.
    SortBy,
    /// Packs the icons into the first cells, in their order on the grid.
    CleanUp,
    /// Opens the desktop's folder in Files.
    OpenInFiles,
    /// Lists the desktop's folder again.
    Refresh,
    /// Opens Settings, where the desktop's look is chosen.
    Appearance,
    /// Opens the icon.
    Open,
    /// Shows the apps that open the icon's file in a submenu.
    OpenWith,
    /// Edits the icon's name in place.
    Rename,
    /// Moves what the icon is to the Trash.
    MoveToTrash,
    /// Puts the icons on the clipboard, to move where pasted.
    Cut,
    /// Puts the icons on the clipboard, to copy where pasted.
    Copy,
    /// Puts the clipboard's files on the desktop.
    Paste,
    /// Puts a shortcut to a Start menu app on the desktop.
    AddToDesktop,
    /// Asks to delete everything in the Trash for good.
    EmptyTrash,
    /// Deletes everything in the Trash for good, once asked.
    ConfirmEmptyTrash,
    /// Keeps it.
    Cancel,
    /// Minimizes the window to the taskbar.
    Minimize,
    /// Shows the minimized window again.
    Restore,
    /// Fills the work area with the window.
    Maximize,
    /// Floats the maximized window again.
    Unmaximize,
    /// Pins the window's app to the taskbar.
    PinToTaskbar,
    /// Unpins the window's or pinned app from the taskbar.
    UnpinFromTaskbar,
    /// Asks the window's app to close.
    Close,
    /// Starts the pinned app.
    OpenApp,
    /// Shows the edges the taskbar goes along, in a submenu.
    TaskbarPosition,
    /// Minimizes every window, or shows them again.
    ShowDesktop,
    /// Opens Settings.
    Settings,
}

impl MenuCommand {
    /// What the item says.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::NewFolder => "New folder",
            Self::NewTextFile => "New text file",
            Self::OpenInTerminal => "Open in Terminal",
            Self::Properties => "Properties",
            Self::SortBy => "Sort by",
            Self::CleanUp => "Clean up",
            Self::OpenInFiles => "Open in Files",
            Self::Refresh => "Refresh",
            Self::Appearance => "Appearance…",
            Self::Open | Self::OpenApp => "Open",
            Self::OpenWith => open_with::OPEN_WITH,
            Self::Rename => "Rename",
            Self::MoveToTrash => "Move to Trash",
            Self::Cut => "Cut",
            Self::Copy => "Copy",
            Self::Paste => "Paste",
            Self::EmptyTrash | Self::ConfirmEmptyTrash => "Empty Trash",
            Self::AddToDesktop => "Add to Desktop",
            Self::Cancel => "Cancel",
            Self::Minimize => "Minimize",
            Self::Restore => "Restore",
            Self::Maximize => "Maximize",
            Self::Unmaximize => "Unmaximize",
            Self::PinToTaskbar => "Pin to taskbar",
            Self::UnpinFromTaskbar => "Unpin from taskbar",
            Self::Close => "Close",
            Self::TaskbarPosition => "Taskbar position",
            Self::ShowDesktop => "Show desktop",
            Self::Settings => "Settings",
        }
    }

    /// Its key, shown muted on the right, as Files shows it.
    #[must_use]
    pub const fn shortcut(self) -> Option<&'static str> {
        match self {
            Self::NewFolder => Some("Ctrl+Shift+N"),
            Self::Refresh => Some("F5"),
            Self::Open | Self::ConfirmEmptyTrash => Some("Enter"),
            Self::Rename => Some("F2"),
            Self::MoveToTrash => Some("Del"),
            Self::Cut => Some("Ctrl+X"),
            Self::Copy => Some("Ctrl+C"),
            Self::Paste => Some("Ctrl+V"),
            Self::Cancel => Some("Esc"),
            Self::ShowDesktop => Some("Logo+D"),
            Self::Properties => Some("Alt+Enter"),
            Self::NewTextFile
            | Self::OpenInTerminal
            | Self::SortBy
            | Self::CleanUp
            | Self::OpenInFiles
            | Self::Appearance
            | Self::OpenWith
            | Self::AddToDesktop
            | Self::EmptyTrash
            | Self::Minimize
            | Self::Restore
            | Self::Maximize
            | Self::Unmaximize
            | Self::PinToTaskbar
            | Self::UnpinFromTaskbar
            | Self::Close
            | Self::OpenApp
            | Self::TaskbarPosition
            | Self::Settings => None,
        }
    }

    /// Whether it destroys something.
    #[must_use]
    pub const fn danger(self) -> bool {
        matches!(self, Self::EmptyTrash | Self::ConfirmEmptyTrash)
    }

    /// Whether it opens a submenu rather than doing something.
    #[must_use]
    pub const fn opens_submenu(self) -> bool {
        matches!(self, Self::OpenWith | Self::SortBy | Self::TaskbarPosition)
    }
}

/// A context menu's line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuLine {
    /// Something to choose.
    Item(MenuCommand),
    /// A muted line of text: a confirmation's question.
    Caption(String),
    /// A hairline between groups.
    Divider,
}

impl MenuLine {
    /// The line's kind, which sets its height.
    #[must_use]
    pub const fn kind(&self) -> MenuLineKind {
        match self {
            Self::Item(_) => MenuLineKind::Item,
            Self::Caption(_) => MenuLineKind::Caption,
            Self::Divider => MenuLineKind::Divider,
        }
    }

    /// Whether it is something to choose.
    #[must_use]
    pub const fn is_item(&self) -> bool {
        matches!(self, Self::Item(_))
    }

    /// The line as the menu widget draws it, its action `index`.
    #[must_use]
    pub fn entry(&self, index: usize) -> MenuEntry<'_, usize> {
        match self {
            Self::Item(command) => MenuEntry::Item(MenuItem {
                label: command.label(),
                shortcut: command.shortcut(),
                checked: None,
                danger: command.danger(),
                submenu: command.opens_submenu(),
                icon: None,
                action: index,
            }),
            Self::Caption(text) => MenuEntry::Caption(text),
            Self::Divider => MenuEntry::Divider,
        }
    }
}

/// What sizes menu cards to their text and places a click in a name being
/// edited: the theme's font, as the shell renderer draws it, loaded when
/// first needed and again when the theme's font changes; or a font the
/// caller chose, as it chose the renderer's.
#[derive(Debug)]
enum MenuText {
    Unloaded,
    Themed(Option<String>, TextRenderer),
    Fixed(TextRenderer),
}

impl MenuText {
    /// The renderer for `font`, unless fixed.
    fn renderer(&mut self, font: Option<&String>) -> Option<&mut TextRenderer> {
        let stale = match self {
            Self::Unloaded => true,
            Self::Themed(loaded, _) => loaded.as_ref() != font,
            Self::Fixed(_) => false,
        };
        if stale {
            *self = Self::Themed(font.cloned(), TextRenderer::new(font.map(String::as_str)));
        }
        match self {
            Self::Themed(_, text) | Self::Fixed(text) => Some(text),
            Self::Unloaded => None,
        }
    }

    /// A menu card's width for `entries`, measured in `font` unless fixed.
    fn width(&mut self, font: Option<&String>, entries: &[MenuEntry<'_, usize>]) -> i32 {
        self.renderer(font).map_or(MENU_WIDTH.0, |text| {
            menu_width_by(entries, |label, style| text.label_width(label, style))
        })
    }
}

/// What a context menu was opened on: the desktop, one of its icons, a
/// Start menu app, a window's taskbar button, a pinned app by its id, or
/// the taskbar.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum MenuTarget {
    Desktop,
    Item(String),
    App(Box<AppEntry>),
    Window(WindowId),
    Pinned(String),
    Taskbar,
}

/// The edges the taskbar's `Taskbar position` offers, in its order.
const TASKBAR_POSITIONS: [TaskbarPosition; 2] = [TaskbarPosition::Bottom, TaskbarPosition::Top];

/// A submenu of a few fixed choices, the desktop's `Sort by` or the
/// taskbar's `Taskbar position`: whether it is shown, and its lit line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Choices {
    open: bool,
    hovered: Option<usize>,
}

/// Fixed choices' items, as the menu widget draws them: each `labels`'
/// item checked as `checked` says of its index, its action `action` of it.
fn choice_entries<A>(
    labels: impl Iterator<Item = &'static str>,
    checked: impl Fn(usize) -> Option<bool>,
    action: impl Fn(usize) -> A,
) -> Vec<MenuEntry<'static, A>> {
    labels
        .enumerate()
        .map(|(index, label)| {
            MenuEntry::Item(MenuItem {
                label,
                shortcut: None,
                checked: checked(index),
                danger: false,
                submenu: false,
                icon: None,
                action: action(index),
            })
        })
        .collect()
}

/// What the taskbar's `Taskbar position` calls `position`.
const fn position_label(position: TaskbarPosition) -> &'static str {
    match position {
        TaskbarPosition::Bottom => "Bottom",
        TaskbarPosition::Top => "Top",
        TaskbarPosition::Hidden => "Hidden",
    }
}

/// The submenu beside a context menu: a file's `Open with`, the desktop's
/// `Sort by`, or the taskbar's `Taskbar position` with the edge it is
/// along checked, shut until its item is pointed at or chosen.
#[derive(Debug, Clone, PartialEq)]
pub enum Submenu {
    OpenWith(OpenWith),
    SortBy(Choices),
    TaskbarPosition(Choices, TaskbarPosition),
}

impl Submenu {
    /// Whether it is shown.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        match self {
            Self::OpenWith(open_with) => open_with.is_open(),
            Self::SortBy(choices) | Self::TaskbarPosition(choices, _) => choices.open,
        }
    }

    /// Whether the keyboard is in it: it is open with a line lit.
    #[must_use]
    pub const fn is_focused(&self) -> bool {
        match self {
            Self::OpenWith(open_with) => open_with.is_focused(),
            Self::SortBy(choices) | Self::TaskbarPosition(choices, _) => {
                choices.open && choices.hovered.is_some()
            }
        }
    }

    /// The lit line, by index.
    #[must_use]
    pub const fn hovered(&self) -> Option<usize> {
        match self {
            Self::OpenWith(open_with) => open_with.hovered(),
            Self::SortBy(choices) | Self::TaskbarPosition(choices, _) => choices.hovered,
        }
    }

    /// How far down it is scrolled.
    #[must_use]
    pub const fn scroll_offset(&self) -> i32 {
        match self {
            Self::OpenWith(open_with) => open_with.scroll_offset(),
            Self::SortBy(_) | Self::TaskbarPosition(..) => 0,
        }
    }

    /// Its lines, each item's action `action` of its index.
    pub fn entries<A>(&self, action: impl Fn(usize) -> A) -> Vec<MenuEntry<'_, A>> {
        match self {
            Self::OpenWith(open_with) => open_with.entries(action),
            Self::SortBy(_) => {
                choice_entries(SortKey::ALL.iter().map(|key| key.label()), |_| None, action)
            }
            Self::TaskbarPosition(_, current) => choice_entries(
                TASKBAR_POSITIONS.into_iter().map(position_label),
                |index| Some(TASKBAR_POSITIONS.get(index) == Some(current)),
                action,
            ),
        }
    }

    /// How many fixed choices it offers; none for `Open with`.
    const fn choices(&self) -> usize {
        match self {
            Self::OpenWith(_) => 0,
            Self::SortBy(_) => SortKey::ALL.len(),
            Self::TaskbarPosition(..) => TASKBAR_POSITIONS.len(),
        }
    }

    /// Each of its lines' heights.
    #[must_use]
    pub fn heights(&self) -> Vec<i32> {
        menu_heights(&self.entries(|index| index))
    }

    /// Shows it; with its first item lit when opened from the `keyboard`.
    fn open(&mut self, keyboard: bool) {
        match self {
            Self::OpenWith(open_with) => open_with.open(keyboard),
            Self::SortBy(choices) | Self::TaskbarPosition(choices, _) => {
                choices.open = true;
                choices.hovered = keyboard.then_some(0);
            }
        }
    }

    fn close(&mut self) {
        match self {
            Self::OpenWith(open_with) => open_with.close(),
            Self::SortBy(choices) | Self::TaskbarPosition(choices, _) => {
                *choices = Choices::default();
            }
        }
    }

    /// Lights line `index` when it is an item.
    fn hover(&mut self, index: usize) {
        let count = self.choices();
        match self {
            Self::OpenWith(open_with) => {
                open_with.hover(index);
            }
            Self::SortBy(choices) | Self::TaskbarPosition(choices, _) => {
                if index < count {
                    choices.hovered = Some(index);
                }
            }
        }
    }

    /// Lights the item after or before the lit one.
    fn step(&mut self, down: bool) {
        let items: Vec<usize> = (0..self.choices()).collect();
        match self {
            Self::OpenWith(open_with) => open_with.step(down),
            Self::SortBy(choices) | Self::TaskbarPosition(choices, _) => {
                choices.hovered = menu_step(&items, choices.hovered, down);
            }
        }
    }

    /// Scrolls by `delta` pixels inside a card `card_height` tall.
    fn scroll(&mut self, delta: i32, card_height: i32) {
        if let Self::OpenWith(open_with) = self {
            open_with.scroll(delta, card_height);
        }
    }

    /// Scrolls the lit line into a card `card_height` tall.
    fn keep_hovered_in_view(&mut self, card_height: i32) {
        if let Self::OpenWith(open_with) = self {
            open_with.keep_hovered_in_view(card_height);
        }
    }
}

/// An open context menu, or a delete's confirmation: a card of lines in
/// groups at the pointer, kept in the work area, and the submenu of its
/// item that has one beside it.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextMenu {
    /// The card.
    pub rect: Rect,
    /// Its lines, top to bottom.
    pub lines: Vec<MenuLine>,
    /// The item the pointer or the arrow keys are on, by its line.
    pub hovered: Option<usize>,
    /// The submenu of its `Open with` or `Sort by` item, if any, and its
    /// card's width.
    pub submenu: Option<Submenu>,
    submenu_width: i32,
    /// Where it was opened, and the work area it is kept in.
    at: (i32, i32),
    bounds: Rect,
    target: MenuTarget,
}

impl ContextMenu {
    /// Its lines as the menu widget draws them, each item's action its
    /// line.
    #[must_use]
    pub fn entries(&self) -> Vec<MenuEntry<'_, usize>> {
        (0..)
            .zip(&self.lines)
            .map(|(index, line)| line.entry(index))
            .collect()
    }

    /// Each line's height, top to bottom.
    #[must_use]
    pub fn heights(&self) -> Vec<i32> {
        line_heights(&self.lines)
    }

    /// The `index`th line's row, whatever it is.
    #[must_use]
    pub fn row(&self, index: usize) -> Option<Rect> {
        menu_row_rect(self.rect, &self.heights(), index)
    }

    /// The `index`th line's row, when it is an item.
    #[must_use]
    pub fn item(&self, index: usize) -> Option<Rect> {
        self.lines
            .get(index)
            .is_some_and(MenuLine::is_item)
            .then(|| self.row(index))
            .flatten()
    }

    /// The open submenu's card, beside its item's row.
    #[must_use]
    pub fn submenu(&self) -> Option<Rect> {
        let submenu = self.submenu.as_ref().filter(|submenu| submenu.is_open())?;
        let line = self.submenu_line()?;
        Some(submenu_card_rect(
            self.rect,
            self.row(line)?,
            self.bounds,
            self.submenu_width,
            &submenu.heights(),
        ))
    }

    /// The open submenu's `index`th line's visible row, when it is an item.
    #[must_use]
    pub fn submenu_item(&self, index: usize) -> Option<Rect> {
        let submenu = self.submenu.as_ref()?;
        let entries = submenu.entries(|index| index);
        matches!(entries.get(index), Some(MenuEntry::Item(_)))
            .then(|| {
                menu_row_rect_scrolled(
                    self.submenu()?,
                    &menu_heights(&entries),
                    index,
                    submenu.scroll_offset(),
                )
            })
            .flatten()
    }

    /// Where it draws: its card and its submenu's.
    #[must_use]
    pub fn area(&self) -> Rect {
        self.submenu()
            .map_or(self.rect, |submenu| self.rect.union(submenu))
    }

    /// Whether `x`, `y` is on its card or its submenu's.
    #[must_use]
    pub fn contains(&self, x: i32, y: i32) -> bool {
        self.rect.contains(x, y) || self.submenu().is_some_and(|submenu| submenu.contains(x, y))
    }

    /// The line of the item that opens its submenu.
    fn submenu_line(&self) -> Option<usize> {
        self.lines
            .iter()
            .position(|line| matches!(line, MenuLine::Item(command) if command.opens_submenu()))
    }

    /// The lines that are items, by index.
    fn items(&self) -> impl Iterator<Item = usize> + '_ {
        self.lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.is_item())
            .map(|(index, _)| index)
    }

    fn item_at(&self, x: i32, y: i32) -> Option<usize> {
        self.items()
            .find(|&index| self.row(index).is_some_and(|row| row.contains(x, y)))
    }

    /// The open submenu's item at `x`, `y`.
    fn submenu_item_at(&self, x: i32, y: i32) -> Option<usize> {
        let count = self.submenu.as_ref()?.heights().len();
        (0..count).find(|&index| {
            self.submenu_item(index)
                .is_some_and(|row| row.contains(x, y))
        })
    }
}

/// Each of `lines`' heights.
fn line_heights(lines: &[MenuLine]) -> Vec<i32> {
    lines.iter().map(|line| line.kind().height()).collect()
}

/// `groups`' lines, a divider between each two that have any.
fn grouped(groups: Vec<Vec<MenuLine>>) -> Vec<MenuLine> {
    let mut lines = Vec::new();
    for group in groups.into_iter().filter(|group| !group.is_empty()) {
        if !lines.is_empty() {
            lines.push(MenuLine::Divider);
        }
        lines.extend(group);
    }
    lines
}

/// Where files dropped on the desktop go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopDrop {
    /// Onto the desktop itself.
    Desktop,
    /// Into the desktop's folder by this name.
    Folder(String),
    /// Into the Trash, on its icon.
    Trash,
}

impl WindowManager {
    // ---- State the compositor and the renderer read ---------------------

    /// Shows the icons of `items`, in `dir`, each in its cell: the
    /// selection, a rename and a menu stay while what they are on does.
    pub fn set_desktop(&mut self, dir: PathBuf, items: Vec<DesktopItem>) {
        if self.desktop.dir.as_ref() == Some(&dir) && self.desktop.items == items {
            return;
        }
        // A drag whose icon went drops what it carried, while what it drew
        // can still be found to be redrawn.
        if let Some(Drag::DesktopItems { pressed, .. }) = &self.drag
            && !items.iter().any(|item| &item.name == pressed)
        {
            self.end_desktop_drag();
            self.drag = None;
        }
        self.damage_desktop();
        self.desktop.dir = Some(dir);
        self.desktop.items = items;
        self.show_handler_icons();
        let names: HashSet<String> = self
            .desktop
            .items
            .iter()
            .map(|item| item.name.clone())
            .collect();
        let desktop = &mut self.desktop;
        desktop.selected.retain(|name| names.contains(name));
        desktop.glides.retain(|(name, _)| names.contains(name));
        if desktop
            .anchor
            .as_ref()
            .is_some_and(|name| !names.contains(name))
        {
            desktop.anchor = None;
        }
        if desktop
            .rename
            .as_ref()
            .is_some_and(|rename| !names.contains(&rename.name))
        {
            desktop.rename = None;
        }
        if let Some(ContextMenu {
            target: MenuTarget::Item(name),
            ..
        }) = &desktop.menu
            && !names.contains(name)
        {
            self.close_context_menu();
        }
        self.desktop.last_click = None;
        self.layout_desktop();
        if matches!(self.hover, Some(Hover::DesktopIcon(_))) {
            self.hover = None;
        }
        self.damage_desktop();
        let (x, y) = self.pointer;
        if self.drag.is_none() {
            let hit = self.hit_test(x, y);
            self.update_hover(hit);
        }
    }

    /// The icons, in the order the folder listed them.
    #[must_use]
    pub fn desktop_items(&self) -> &[DesktopItem] {
        if self.desktop_active() {
            &self.desktop.items
        } else {
            &[]
        }
    }

    /// The icon the `index`th icon's page shows: its file's default app's,
    /// when that isn't the browser ([`mime::document_app_for`]).
    #[must_use]
    pub fn desktop_handler_icon(&self, index: usize) -> Option<&AppIcon> {
        self.desktop_items().get(index)?;
        self.desktop.handler_icons.get(index)?.as_ref()
    }

    /// The `index`th icon's file, which a thumbnail shows when it is a
    /// picture: its path, when it last changed and its length. None for
    /// anything but a file, or for a link.
    #[must_use]
    pub fn desktop_file(&self, index: usize) -> Option<(PathBuf, (SystemTime, u64))> {
        let item = self.desktop_items().get(index)?;
        if item.link || !matches!(item.kind, DesktopKind::File(_)) {
            return None;
        }
        let seconds = Duration::from_secs(u64::try_from(item.modified).ok()?);
        let modified = SystemTime::UNIX_EPOCH.checked_add(seconds)?;
        Some((
            self.desktop.dir.as_ref()?.join(&item.name),
            (modified, item.size),
        ))
    }

    /// The icon the `index`th item is drawn with: a shortcut's app's, a
    /// folder, the Trash, or a page showing its default app or its kind.
    #[must_use]
    pub fn desktop_icon(&self, index: usize) -> Option<AppIcon> {
        let item = self.desktop_items().get(index)?;
        Some(match &item.kind {
            DesktopKind::Shortcut(app) => AppIcon::for_app(app),
            DesktopKind::Folder => AppIcon::Files,
            DesktopKind::Trash { full } => AppIcon::Trash { full: *full },
            DesktopKind::File(glyph) => match self.desktop_handler_icon(index) {
                Some(app) => AppIcon::Document(Box::new(app.clone())),
                None => AppIcon::File(*glyph),
            },
        })
    }

    /// Sets what opens which file ([`MimeApps`]).
    pub fn set_mime_apps(&mut self, mime_apps: MimeApps) {
        self.desktop.mime_apps = mime_apps;
        self.show_handler_icons();
    }

    /// Sets the apps that open files, `NoDisplay` ones too.
    pub(super) fn set_file_handlers(&mut self, apps: Vec<AppEntry>) {
        self.desktop.handlers = apps;
        self.show_handler_icons();
    }

    /// The apps that open the file at `path`, its default first
    /// ([`mime::handlers_for`]).
    #[must_use]
    pub fn file_handlers(&self, path: &Path) -> Vec<&AppEntry> {
        mime::handlers_for(path, &self.desktop.handlers, &self.desktop.mime_apps)
    }

    /// The MIME type of the file at `path`, by its name
    /// ([`MimeApps::mime_type`]).
    #[must_use]
    pub fn file_mime_type(&self, path: &Path) -> Option<String> {
        self.desktop.mime_apps.mime_type(path)
    }

    /// Puts each file's default app's icon on its page, redrawing the
    /// icons when one changed.
    fn show_handler_icons(&mut self) {
        let desktop = &self.desktop;
        let icons: Vec<Option<AppIcon>> = desktop
            .items
            .iter()
            .map(|item| {
                let dir = desktop.dir.as_ref()?;
                if !matches!(item.kind, DesktopKind::File(_)) {
                    return None;
                }
                let path = dir.join(&item.name);
                mime::document_app_for(&path, &desktop.handlers, &desktop.mime_apps)
                    .map(AppIcon::for_app)
            })
            .collect();
        if icons != self.desktop.handler_icons {
            self.desktop.handler_icons = icons;
            self.damage_desktop();
        }
    }

    /// Whether the `index`th icon is selected.
    #[must_use]
    pub fn desktop_is_selected(&self, index: usize) -> bool {
        self.desktop_items()
            .get(index)
            .is_some_and(|item| self.desktop.selected.contains(&item.name))
    }

    /// The selected icon the keyboard is on: the one last clicked or moved
    /// to, while it is selected.
    #[must_use]
    pub fn desktop_selected(&self) -> Option<usize> {
        let name = self
            .desktop
            .anchor
            .as_ref()
            .filter(|name| self.desktop.selected.contains(*name))?;
        self.desktop_index(name)
    }

    /// The selected icons' file names, in their order on the grid.
    #[must_use]
    pub fn desktop_selection(&self) -> Vec<&str> {
        self.desktop_grid_order()
            .into_iter()
            .filter(|&index| self.desktop_is_selected(index))
            .map(|index| self.desktop.items[index].name.as_str())
            .collect()
    }

    /// The icon being renamed, the box its name is edited in, and the
    /// name as edited so far.
    #[must_use]
    pub fn desktop_rename(&self) -> Option<(usize, Rect, &TextField)> {
        let rename = self.desktop.rename.as_ref()?;
        let index = self.desktop_index(&rename.name)?;
        Some((index, self.rename_rect(index)?, &rename.field))
    }

    /// The open context menu.
    #[must_use]
    pub const fn context_menu(&self) -> Option<&ContextMenu> {
        self.desktop.menu.as_ref()
    }

    /// Whether the desktop has the keyboard rather than a window.
    #[must_use]
    pub fn desktop_focused(&self) -> bool {
        self.desktop_active() && self.focused().is_none()
    }

    /// Where files dropped at `x`, `y` go: onto the desktop, or into the
    /// folder or the Trash whose icon is there; `None` when something else
    /// is there.
    #[must_use]
    pub fn desktop_drop_target(&self, x: i32, y: i32) -> Option<DesktopDrop> {
        if !self.desktop_active() {
            return None;
        }
        match self.hit_test(x, y) {
            Hit::Desktop => Some(DesktopDrop::Desktop),
            Hit::DesktopIcon(index) => {
                let item = self.desktop.items.get(index)?;
                Some(if item.is_folder() {
                    DesktopDrop::Folder(item.name.clone())
                } else if item.is_trash() {
                    DesktopDrop::Trash
                } else {
                    DesktopDrop::Desktop
                })
            }
            _ => None,
        }
    }

    /// Tells the desktop what files the clipboard holds now, and whether
    /// they were cut: `Paste` shows while it holds any, and those cut from
    /// the desktop's folder draw faded.
    pub fn set_clipboard_files(&mut self, paths: &[PathBuf], cut: bool) {
        self.desktop.clipboard_files = !paths.is_empty();
        let dir = self.desktop.dir.as_deref();
        let names: HashSet<String> = paths
            .iter()
            .filter(|_| cut)
            .filter(|path| dir.is_some() && path.parent() == dir)
            .filter_map(|path| path.file_name()?.to_str().map(str::to_owned))
            .collect();
        if names != self.desktop.cut {
            self.desktop.cut = names;
            self.damage_desktop();
        }
    }

    /// Whether the `index`th icon is cut to the clipboard: it draws faded.
    #[must_use]
    pub fn desktop_cut(&self, index: usize) -> bool {
        self.desktop_items()
            .get(index)
            .is_some_and(|item| self.desktop.cut.contains(&item.name))
    }

    /// Selects only the icon called `name`, as after it was made or
    /// renamed.
    pub fn select_desktop_item(&mut self, name: &str) {
        if self.desktop_index(name).is_some() {
            self.select_desktop(Some(name.to_owned()));
        }
    }

    /// Selects the icon called `name` and edits its name in place, the
    /// part before its extension selected; shortcuts keep their names.
    pub fn begin_desktop_rename(&mut self, name: &str) {
        let Some(index) = self.desktop_index(name) else {
            return;
        };
        let item = &self.desktop.items[index];
        if matches!(
            item.kind,
            DesktopKind::Shortcut(_) | DesktopKind::Trash { .. }
        ) {
            return;
        }
        let mut field = TextField::new(&item.name);
        match item.name.rfind('.') {
            Some(dot) if dot > 0 && !item.is_folder() => field.select(0..dot),
            _ => field.select_all(),
        }
        self.focus_desktop();
        self.select_desktop(Some(name.to_owned()));
        self.desktop.rename = Some(Rename {
            name: name.to_owned(),
            field,
        });
        self.damage_desktop_item(index);
    }

    /// Puts `text` in place of the selection of the name being edited, as
    /// a paste from the clipboard.
    pub fn paste_into_desktop_rename(&mut self, text: &str) {
        let rect = self.desktop_rename().map(|(_, rect, _)| rect);
        let Some(rename) = &mut self.desktop.rename else {
            return;
        };
        if rename.field.insert(text)
            && let Some(rect) = rect
        {
            self.damage.add(rect);
        }
    }

    /// The selected icon the keyboard is on's file name, if any.
    #[must_use]
    pub fn desktop_selected_name(&self) -> Option<&str> {
        let index = self.desktop_selected()?;
        Some(self.desktop.items[index].name.as_str())
    }

    /// What a press set off besides what it did, to carry out as it
    /// settles: a rename a press elsewhere committed, or closing an earlier
    /// Quick Look panel replaced by a new one.
    pub fn take_deferred_action(&mut self) -> Option<ShellAction> {
        self.desktop.deferred.pop_front()
    }

    pub(super) fn defer_action(&mut self, action: Option<ShellAction>) {
        if let Some(action) = action {
            self.desktop.deferred.push_back(action);
        }
    }

    // ---- Input -------------------------------------------------------------

    /// Whether there is a desktop to show: a folder, and chrome around
    /// windows.
    pub(super) fn desktop_active(&self) -> bool {
        self.desktop.dir.is_some() && !self.is_borderless()
    }

    /// The icon called `name`, by its index.
    fn desktop_index(&self, name: &str) -> Option<usize> {
        self.desktop_items()
            .iter()
            .position(|item| item.name == name)
    }

    /// The icon at `x`, `y`.
    pub(super) fn desktop_item_at(&self, x: i32, y: i32) -> Option<usize> {
        (0..self.desktop_items().len()).find(|&index| {
            self.desktop_tile(index)
                .is_some_and(|tile| tile.contains(x, y))
        })
    }

    /// The desktop takes the keyboard from the focused window.
    fn focus_desktop(&mut self) {
        if self.desktop.focused {
            return;
        }
        let window = self
            .focused()
            .and_then(|id| self.window(id))
            .map(|window| window.rect);
        self.desktop.focused = true;
        if let Some(rect) = window {
            self.damage_frame(rect);
        }
        self.damage_taskbar();
        // The selection takes the accent.
        self.damage_desktop_selection();
    }

    /// A window takes the keyboard: a rename in progress is committed.
    pub(super) fn leave_desktop(&mut self) {
        let was_focused = self.desktop.focused || self.focused().is_none();
        self.desktop.focused = false;
        if was_focused {
            // The selection turns neutral.
            self.damage_desktop_selection();
            if self.desktop.rename.is_some() {
                let action = self.commit_rename();
                self.defer_action(action);
            }
        }
    }

    /// A press that reached the desktop: its icon, or the desktop around
    /// them. The primary button selects as `Ctrl` and `Shift` say and
    /// starts what a drag from there does: moving the selection from an
    /// icon, or a marquee from around them.
    pub(super) fn press_desktop(
        &mut self,
        hit: Hit,
        (x, y): (i32, i32),
        button: MouseButton,
        now: Instant,
    ) -> Option<ShellAction> {
        if !self.desktop_active() {
            return None;
        }
        self.focus_desktop();
        let index = match hit {
            Hit::DesktopIcon(index) => Some(index),
            _ => None,
        };
        let item = index
            .and_then(|index| self.desktop.items.get(index))
            .cloned();
        match button {
            MouseButton::Right => {
                // A menu on a selected icon acts on the selection.
                match &item {
                    Some(item) if self.desktop.selected.contains(&item.name) => {
                        self.desktop.anchor = Some(item.name.clone());
                    }
                    _ => self.select_desktop(item.as_ref().map(|item| item.name.clone())),
                }
                let (groups, target, submenu) = self.desktop_menu(item);
                self.open_context_menu((x, y), groups, target, submenu, false);
                None
            }
            MouseButton::Left => {
                let (ctrl, shift) = (self.modifiers.ctrl.held(), self.modifiers.shift.held());
                let Some((index, item)) = index.zip(item) else {
                    self.desktop.last_click = None;
                    self.start_marquee((x, y), ctrl || shift);
                    return None;
                };
                let collapse = !ctrl && !shift && self.desktop.selected.contains(&item.name);
                if ctrl {
                    self.toggle_desktop_selection(&item.name);
                } else if shift {
                    self.select_desktop_range(index);
                } else if !collapse {
                    self.select_desktop(Some(item.name.clone()));
                }
                let double = self.desktop.last_click.take().is_some_and(|(at, last)| {
                    last == index && now.saturating_duration_since(at) <= DOUBLE_CLICK
                });
                if double && !ctrl && !shift {
                    self.select_desktop(Some(item.name.clone()));
                    return self.open_desktop_item(index);
                }
                self.desktop.last_click = Some((now, index));
                if self.desktop.selected.contains(&item.name) {
                    self.start_item_drag((x, y), index, collapse);
                }
                None
            }
            MouseButton::Middle => None,
        }
    }

    /// The groups of lines, target and submenu of the context menu on
    /// `item`, or on the desktop around the icons.
    fn desktop_menu(
        &self,
        item: Option<DesktopItem>,
    ) -> (Vec<Vec<MenuLine>>, MenuTarget, Option<Submenu>) {
        let item_line = |command| vec![MenuLine::Item(command)];
        match item {
            Some(DesktopItem {
                name,
                kind: DesktopKind::Trash { full },
                ..
            }) => {
                let empty = if full {
                    item_line(MenuCommand::EmptyTrash)
                } else {
                    Vec::new()
                };
                let groups = vec![item_line(MenuCommand::Open), empty];
                (groups, MenuTarget::Item(name), None)
            }
            Some(item) => {
                let change = if matches!(item.kind, DesktopKind::Shortcut(_)) {
                    item_line(MenuCommand::MoveToTrash)
                } else {
                    vec![
                        MenuLine::Item(MenuCommand::Rename),
                        MenuLine::Item(MenuCommand::MoveToTrash),
                    ]
                };
                let mut open = item_line(MenuCommand::Open);
                // A terminal opens in a real folder, never through a link.
                if item.is_folder() && !item.link {
                    open.push(MenuLine::Item(MenuCommand::OpenInTerminal));
                }
                let mut open_with = None;
                if matches!(item.kind, DesktopKind::File(_))
                    && let Some(dir) = &self.desktop.dir
                {
                    let path = dir.join(&item.name);
                    let apps = self.file_handlers(&path);
                    let apps = apps
                        .into_iter()
                        .map(|app| (FileHandler::from(app), AppIcon::for_app(app)))
                        .collect();
                    open_with = OpenWith::new(&path, apps);
                }
                if open_with.is_some() {
                    open.push(MenuLine::Item(MenuCommand::OpenWith));
                }
                let submenu = open_with.map(Submenu::OpenWith);
                let edit = vec![
                    MenuLine::Item(MenuCommand::Cut),
                    MenuLine::Item(MenuCommand::Copy),
                ];
                let groups = vec![open, edit, change, item_line(MenuCommand::Properties)];
                (groups, MenuTarget::Item(item.name), submenu)
            }
            None => (
                vec![
                    [MenuCommand::NewFolder, MenuCommand::NewTextFile]
                        .into_iter()
                        .chain(self.desktop.clipboard_files.then_some(MenuCommand::Paste))
                        .map(MenuLine::Item)
                        .collect(),
                    vec![
                        MenuLine::Item(MenuCommand::SortBy),
                        MenuLine::Item(MenuCommand::CleanUp),
                    ],
                    vec![
                        MenuLine::Item(MenuCommand::OpenInFiles),
                        MenuLine::Item(MenuCommand::OpenInTerminal),
                        MenuLine::Item(MenuCommand::Refresh),
                    ],
                    item_line(MenuCommand::Appearance),
                ],
                MenuTarget::Desktop,
                Some(Submenu::SortBy(Choices::default())),
            ),
        }
    }

    /// A press while the Properties card shows, as it says, or while a name
    /// is edited or a context menu is open: in the
    /// box the name is edited in it places the caret, and the menu takes
    /// it; anywhere else it commits the name and closes the menu, and goes
    /// on to do what it does.
    pub(super) fn press_desktop_popups(
        &mut self,
        hit: Hit,
        (x, y): (i32, i32),
        button: MouseButton,
        now: Instant,
    ) -> ControlFlow<Option<ShellAction>> {
        // The Properties card is modal: a press on its Close button or off
        // it closes it, and nothing beneath takes the press.
        if let Some((_, layout)) = self.desktop_properties() {
            let close = button == MouseButton::Left && layout.close.contains(x, y);
            if close || !layout.card.contains(x, y) {
                self.close_desktop_properties();
            }
            return ControlFlow::Break(None);
        }
        if self.desktop.rename.is_some() {
            if let Some((_, field, _)) = self.desktop_rename()
                && field.contains(x, y)
            {
                if button == MouseButton::Left {
                    self.place_rename_caret(field, x);
                }
                return ControlFlow::Break(None);
            }
            let action = self.commit_rename();
            self.defer_action(action);
        }
        if self.desktop.menu.is_some() {
            if hit == Hit::ContextMenu {
                return ControlFlow::Break(self.press_context_menu((x, y), button, now));
            }
            self.close_context_menu();
        }
        ControlFlow::Continue(())
    }

    /// Puts the caret of the name being edited in the box `field` where a
    /// click at screen `x` lands: the character boundary nearest it, as
    /// the name is drawn.
    fn place_rename_caret(&mut self, field: Rect, x: i32) {
        let font = self.style.font.clone();
        let desktop = &mut self.desktop;
        let (Some(rename), Some(text)) =
            (&mut desktop.rename, desktop.text.renderer(font.as_ref()))
        else {
            return;
        };
        let inner = field.width() - 2 * RENAME_PADDING;
        let caret = caret_at(
            &rename.field,
            x - field.x() - RENAME_PADDING,
            inner,
            |bytes| text.cursor_x(rename.field.text(), bytes, DESKTOP_LABEL),
        );
        if rename.field.selection() != (caret..caret) {
            rename.field.select(caret..caret);
            self.damage.add(field);
        }
    }

    /// The action opening the `index`th icon: an app starts, a folder and
    /// the Trash open in Files and a file in its default app.
    fn open_desktop_item(&self, index: usize) -> Option<ShellAction> {
        let item = self.desktop_items().get(index)?;
        let path = self.desktop.dir.as_ref()?.join(&item.name);
        Some(match &item.kind {
            DesktopKind::Shortcut(app) => ShellAction::LaunchApp((**app).clone()),
            DesktopKind::Folder => ShellAction::OpenDesktopFolder(path),
            DesktopKind::File(_) => ShellAction::OpenDesktopFile(path),
            DesktopKind::Trash { .. } => ShellAction::OpenTrash,
        })
    }

    /// What a command on the icon called `name` acts on: the selection, in
    /// its order on the grid, when the icon is in it, or else the icon;
    /// never the Trash.
    fn desktop_targets(&self, name: &str) -> Vec<String> {
        let names: Vec<String> = if self.desktop.selected.contains(name) {
            self.desktop_selection()
                .into_iter()
                .map(str::to_owned)
                .collect()
        } else {
            vec![name.to_owned()]
        };
        names
            .into_iter()
            .filter(|name| {
                self.desktop_index(name)
                    .is_some_and(|index| !self.desktop.items[index].is_trash())
            })
            .collect()
    }

    /// A key while the desktop has the keyboard: the arrows move the
    /// selection through the grid and `Home` and `End` to its ends, which
    /// an open Quick Look follows, `Enter` opens it, `Alt+Enter` shows its
    /// Properties card, `F2` renames it,
    /// `Ctrl+A` selects every icon, `Delete` moves the selection to the
    /// Trash, `Shift+Delete` asks to delete it for good and `Escape` clears
    /// it; `Ctrl+Shift+N` makes a folder and `F5` or `Ctrl+R` lists the
    /// folder again, the keys its menus show. While a name is edited, keys
    /// edit it.
    pub(super) fn desktop_key(&mut self, code: &str, keysym: u32) -> Option<ShellAction> {
        if self.desktop.rename.is_some() {
            return self.rename_key(code, keysym);
        }
        let modifiers = self.modifiers;
        let (ctrl, shift) = (modifiers.ctrl.held(), modifiers.shift.held());
        let plain_alt = modifiers.alt.held() && !modifiers.logo.held() && !ctrl && !shift;
        if plain_alt && matches!(code, "Enter" | "NumpadEnter") {
            let index = self.desktop_selected()?;
            let item = &self.desktop_items()[index];
            return (!matches!(item.kind, DesktopKind::Trash { .. }))
                .then(|| ShellAction::DesktopProperties(item.name.clone()));
        }
        if modifiers.alt.held() || modifiers.logo.held() {
            return None;
        }
        match code {
            "KeyN" if ctrl && shift => return Some(ShellAction::DesktopNewFolder),
            "KeyC" | "KeyX" if ctrl && !shift => {
                let name = self.desktop_selection().first()?.to_string();
                let names = self.desktop_targets(&name);
                let cut = code == "KeyX";
                return (!names.is_empty()).then_some(ShellAction::DesktopCopy { names, cut });
            }
            "KeyV" if ctrl && !shift => return Some(ShellAction::DesktopPaste),
            "KeyR" if ctrl && !shift => return Some(ShellAction::DesktopRefresh),
            "KeyA" if ctrl && !shift => {
                self.select_all_desktop();
                return None;
            }
            _ if ctrl => return None,
            "F5" => return Some(ShellAction::DesktopRefresh),
            _ => {}
        }
        match code {
            "ArrowUp" | "ArrowDown" | "ArrowLeft" | "ArrowRight" => {
                self.move_desktop_selection(code);
                None
            }
            "Home" | "End" => {
                self.select_desktop_end(code == "Home");
                None
            }
            "Enter" | "NumpadEnter" => self
                .desktop_selected()
                .and_then(|index| self.open_desktop_item(index)),
            // Quick Look shows the one file or folder selected.
            "Space" => {
                let [name] = self.desktop_selection()[..] else {
                    return None;
                };
                let item = &self.desktop_items()[self.desktop_index(name)?];
                let path = self.desktop.dir.as_ref()?.join(&item.name);
                matches!(item.kind, DesktopKind::File(_) | DesktopKind::Folder)
                    .then_some(ShellAction::Preview(path))
            }
            "F2" => {
                if let Some(name) = self.desktop_selected_name().map(str::to_owned) {
                    self.begin_desktop_rename(&name);
                }
                None
            }
            "Delete" => {
                let name = self.desktop_selection().first()?.to_string();
                let names = self.desktop_targets(&name);
                if names.is_empty() {
                    return None;
                }
                Some(if shift {
                    ShellAction::DesktopDelete(names)
                } else {
                    ShellAction::DesktopTrash(names)
                })
            }
            "Escape" => {
                self.select_desktop(None);
                None
            }
            _ => None,
        }
    }

    /// Edits the name being renamed: `Enter` commits it and `Escape`
    /// gives up; `Ctrl+C`, `Ctrl+X` and `Ctrl+V` copy, cut and paste
    /// through the clipboard; the rest edit the text.
    fn rename_key(&mut self, code: &str, keysym: u32) -> Option<ShellAction> {
        match code {
            "Enter" | "NumpadEnter" => return self.commit_rename(),
            "Escape" => {
                self.cancel_rename();
                return None;
            }
            _ => {}
        }
        let modifiers = self.modifiers;
        let (shift, ctrl) = (modifiers.shift.held(), modifiers.ctrl.held());
        let rect = self.desktop_rename().map(|(_, rect, _)| rect);
        let chord = ctrl && !shift && !modifiers.alt.held() && !modifiers.logo.held();
        if chord && matches!(code, "KeyC" | "KeyX" | "KeyV") {
            if code == "KeyV" {
                return Some(ShellAction::PasteIntoRename);
            }
            let field = &mut self.desktop.rename.as_mut()?.field;
            let selected = field.text().get(field.selection())?.to_owned();
            if selected.is_empty() {
                return None;
            }
            if code == "KeyX"
                && field.insert("")
                && let Some(rect) = rect
            {
                self.damage.add(rect);
            }
            return Some(ShellAction::CopyText(selected));
        }
        let key = match code {
            "Backspace" => Some(KEY_BACKSPACE),
            "Delete" => Some(KEY_DELETE),
            "ArrowLeft" => Some(KEY_LEFT),
            "ArrowRight" => Some(KEY_RIGHT),
            "Home" => Some(KEY_HOME),
            "End" => Some(KEY_END),
            "KeyA" if ctrl => Some(KEY_A),
            _ => None,
        };
        let typed = (!ctrl && !modifiers.alt.held() && !modifiers.logo.held())
            .then(|| typed_char(keysym, code, shift))
            .flatten();
        let field = &mut self.desktop.rename.as_mut()?.field;
        let changed = match (key, typed) {
            (Some(key), _) => {
                let bits = if shift { SHIFT } else { 0 } | if ctrl { CONTROL } else { 0 };
                field.edit(key, bits)
            }
            (None, Some(typed)) => field.insert(typed.encode_utf8(&mut [0; 4])),
            (None, None) => false,
        };
        if changed && let Some(rect) = rect {
            self.damage.add(rect);
        }
        None
    }

    /// Ends the rename: renaming when the trimmed name is new and not
    /// empty.
    fn commit_rename(&mut self) -> Option<ShellAction> {
        self.damage_rename();
        let rename = self.desktop.rename.take()?;
        let to = rename.field.text().trim();
        (!to.is_empty() && to != rename.name).then(|| ShellAction::DesktopRename {
            from: rename.name,
            to: to.to_owned(),
        })
    }

    fn cancel_rename(&mut self) {
        self.damage_rename();
        self.desktop.rename = None;
    }

    fn damage_rename(&mut self) {
        if let Some((index, _, _)) = self.desktop_rename() {
            self.damage_desktop_item(index);
        }
    }

    /// Moves the selection to the next icon up, down, left or right on the
    /// grid, past empty cells, stopping at the grid's edges; with nothing
    /// selected, it starts at the first icon.
    fn move_desktop_selection(&mut self, code: &str) {
        let next = match self.desktop_selected() {
            Some(index) => self.desktop_neighbor(index, code).unwrap_or(index),
            None => match self.desktop_grid_order().first() {
                Some(&first) => first,
                None => return,
            },
        };
        let name = self.desktop.items.get(next).map(|item| item.name.clone());
        self.select_desktop(name);
    }

    /// Selects only the icon called `name`, the keyboard on it, or
    /// nothing.
    fn select_desktop(&mut self, name: Option<String>) {
        let selected: HashSet<String> = name.iter().cloned().collect();
        self.desktop.anchor.clone_from(&name);
        self.set_desktop_selection(selected);
        if let Some(index) = name.and_then(|name| self.desktop_index(&name)) {
            self.reveal_desktop_item(index);
        }
    }

    /// Adds the icon called `name` to the selection or takes it out, the
    /// keyboard on it.
    fn toggle_desktop_selection(&mut self, name: &str) {
        let mut selected = self.desktop.selected.clone();
        if !selected.remove(name) {
            selected.insert(name.to_owned());
        }
        self.desktop.anchor = Some(name.to_owned());
        self.set_desktop_selection(selected);
    }

    /// Selects the icons from the anchor to the `index`th, in their order
    /// on the grid; from the first icon when there is no anchor.
    fn select_desktop_range(&mut self, index: usize) {
        let order = self.desktop_grid_order();
        let anchor = self
            .desktop
            .anchor
            .as_deref()
            .and_then(|name| self.desktop_index(name))
            .and_then(|anchor| order.iter().position(|&at| at == anchor))
            .unwrap_or(0);
        let Some(to) = order.iter().position(|&at| at == index) else {
            return;
        };
        let selected = order[anchor.min(to)..=anchor.max(to)]
            .iter()
            .map(|&index| self.desktop.items[index].name.clone())
            .collect();
        self.set_desktop_selection(selected);
    }

    /// Selects every icon.
    fn select_all_desktop(&mut self) {
        let selected = self
            .desktop_items()
            .iter()
            .map(|item| item.name.clone())
            .collect();
        self.set_desktop_selection(selected);
    }

    /// Makes `selected` the selection, redrawing the icons that changed.
    fn set_desktop_selection(&mut self, selected: HashSet<String>) {
        let changed: Vec<usize> = (0..self.desktop_items().len())
            .filter(|&index| {
                let name = &self.desktop.items[index].name;
                self.desktop.selected.contains(name) != selected.contains(name)
            })
            .collect();
        self.desktop.selected = selected;
        if !changed.is_empty() {
            let follow = self.quick_look_follows();
            self.defer_action(follow);
        }
        for index in changed {
            self.damage_desktop_item(index);
        }
    }

    /// While Quick Look is open, the one file or folder now selected for it
    /// to show in place, as it follows Files' selection too.
    fn quick_look_follows(&self) -> Option<ShellAction> {
        if !self.windows.iter().any(super::Window::is_panel) {
            return None;
        }
        let [name] = self.desktop_selection()[..] else {
            return None;
        };
        let item = &self.desktop_items()[self.desktop_index(name)?];
        let path = self.desktop.dir.as_ref()?.join(&item.name);
        matches!(item.kind, DesktopKind::File(_) | DesktopKind::Folder)
            .then_some(ShellAction::FollowSelection(path))
    }

    /// Selects the first or, when not `first`, the last icon on the grid.
    fn select_desktop_end(&mut self, first: bool) {
        let order = self.desktop_grid_order();
        let end = if first { order.first() } else { order.last() };
        let name = end
            .and_then(|&index| self.desktop.items.get(index))
            .map(|item| item.name.clone());
        if name.is_some() {
            self.select_desktop(name);
        }
    }

    pub(super) fn damage_desktop_selection(&mut self) {
        for index in 0..self.desktop_items().len() {
            if self.desktop_is_selected(index) {
                self.damage_desktop_item(index);
            }
        }
    }

    // ---- Properties ----------------------------------------------------------

    /// Shows `properties`, an icon's, in the Properties card centered on
    /// the screen, over everything until `Escape`, `Enter`, its Close
    /// button or a press off it dismisses it.
    pub fn show_desktop_properties(&mut self, properties: Properties) {
        self.close_desktop_properties();
        self.close_context_menu();
        self.clear_hover();
        self.desktop.properties = Some(properties);
        self.damage_desktop_properties();
    }

    /// The Properties card showing, and where its parts are.
    #[must_use]
    pub fn desktop_properties(&self) -> Option<(&Properties, PropertiesLayout)> {
        let properties = self.desktop.properties.as_ref()?;
        let (width, height) = self.size();
        let screen = Rect::new_clamped(0, 0, width, height);
        let layout = properties_layout(screen, properties.rows().len());
        Some((properties, layout))
    }

    /// A key while the Properties card shows: `Escape` and `Enter` dismiss
    /// it, and no other reaches anything beneath.
    pub(super) fn desktop_properties_key(&mut self, code: &str) -> Option<ShellAction> {
        if matches!(code, "Escape" | "Enter" | "NumpadEnter") {
            self.close_desktop_properties();
        }
        None
    }

    fn close_desktop_properties(&mut self) {
        self.damage_desktop_properties();
        self.desktop.properties = None;
    }

    fn damage_desktop_properties(&mut self) {
        if let Some((_, layout)) = self.desktop_properties() {
            self.damage.add(layout.card.outset(MENU_SHADOW_EXTENT));
        }
    }

    // ---- Context menus -----------------------------------------------------

    /// Opens a context menu of `groups` of lines at `at`, a divider
    /// between groups, as wide as its text needs within the menus' widths
    /// and flipped to end at `at` when it would cross the work area's
    /// edge, with its item's `submenu` when it has one; its first item lit
    /// when `highlight_first`.
    pub(super) fn open_context_menu(
        &mut self,
        at: (i32, i32),
        groups: Vec<Vec<MenuLine>>,
        target: MenuTarget,
        submenu: Option<Submenu>,
        highlight_first: bool,
    ) {
        self.close_context_menu();
        self.close_control_center();
        self.close_task_preview();
        let lines = grouped(groups);
        let work = self.work_area();
        let entries: Vec<MenuEntry<'_, usize>> = (0..)
            .zip(&lines)
            .map(|(index, line)| line.entry(index))
            .collect();
        let font = self.style.font.as_ref();
        let width = self.desktop.text.width(font, &entries).min(work.width());
        let submenu_width = submenu.as_ref().map_or(0, |submenu| {
            let entries = submenu.entries(|index| index);
            self.desktop.text.width(font, &entries).min(work.width())
        });
        let rect = menu_card_rect(at, work, width, &line_heights(&lines));
        let hovered = if highlight_first {
            lines.iter().position(MenuLine::is_item)
        } else {
            None
        };
        self.desktop.menu = Some(ContextMenu {
            rect,
            lines,
            hovered,
            submenu,
            submenu_width,
            at,
            bounds: work,
            target,
        });
        // Each menu fades in and rises from the next tick, as the Start
        // menu does.
        self.desktop.closing_menu = None;
        self.desktop.menu_shown = Tween::settled(0.0);
        self.desktop.aim.reset();
        self.damage_context_menu(rect);
    }

    /// Opens the Start menu app's context menu at `x`, `y`: open it, pin
    /// it to the taskbar or unpin it, and put a shortcut to it on the
    /// desktop, when there is one.
    pub(super) fn open_app_menu(&mut self, (x, y): (i32, i32), app: AppEntry) {
        let mut first = vec![MenuLine::Item(MenuCommand::Open)];
        if self.pinned_apps().contains(&app.id) {
            first.push(MenuLine::Item(MenuCommand::UnpinFromTaskbar));
        } else if self.pinned_apps().len() < MAX_PINNED_APPS {
            first.push(MenuLine::Item(MenuCommand::PinToTaskbar));
        }
        let mut groups = vec![first];
        if self.desktop.dir.is_some() {
            groups.push(vec![MenuLine::Item(MenuCommand::AddToDesktop)]);
        }
        self.open_context_menu((x, y), groups, MenuTarget::App(Box::new(app)), None, false);
    }

    pub(super) fn close_context_menu(&mut self) {
        self.take_context_menu();
    }

    /// Sizes menus and places clicks in names in `text`'s font, whatever
    /// the theme's, as [`crate::shell::render::ShellRenderer::with_text`]
    /// draws them.
    pub fn measure_menus_with(&mut self, text: TextRenderer) {
        self.desktop.text = MenuText::Fixed(text);
    }

    /// Closes the context menu, which fades out from the next tick, and
    /// returns it.
    fn take_context_menu(&mut self) -> Option<ContextMenu> {
        let menu = self.desktop.menu.take()?;
        self.desktop.aim.reset();
        self.damage_context_menu(menu.area());
        self.desktop.closing_menu = Some(menu.clone());
        Some(menu)
    }

    /// The context menu to draw, open or fading out, and how shown it is,
    /// from 0 to 1: it rises [`MENU_RISE`] pixels into place as it
    /// fades in.
    #[must_use]
    pub fn drawn_context_menu(&self) -> Option<(&ContextMenu, f32)> {
        let (menu, target) = match (&self.desktop.menu, &self.desktop.closing_menu) {
            (Some(menu), _) => (menu, 1.0),
            (None, Some(menu)) => (menu, 0.0),
            (None, None) => return None,
        };
        let shown = self.desktop.menu_shown.toward(target, self.now);
        (shown > 0.0).then_some((menu, shown))
    }

    pub(super) fn close_taskbar_menu(&mut self) {
        if self
            .desktop
            .menu
            .as_ref()
            .is_some_and(|menu| menu.target == MenuTarget::Taskbar)
        {
            self.close_context_menu();
        }
    }

    /// Moves the context menu's fade and the icons' glides on to `now`
    /// from the tick `before`, redrawing them while they run and on the
    /// frame they end; whether one still runs.
    pub(super) fn tick_desktop(&mut self, now: Instant, before: Instant) -> bool {
        if let Some((x, y)) = self.desktop.aim.take_expired(now) {
            self.hover_menu_item(x, y);
        }
        let target = if self.desktop.menu.is_some() {
            1.0
        } else {
            0.0
        };
        let (active, changed) = if self.style.reduced_motion {
            let moved = (self.desktop.menu_shown.value(before) - target).abs() >= f32::EPSILON;
            self.desktop.menu_shown = Tween::settled(target);
            (false, moved)
        } else {
            let before_shown = self.desktop.menu_shown.is_active(before);
            self.desktop.menu_shown.retarget(target, now, FAST);
            (self.desktop.menu_shown.is_active(now), before_shown)
        };
        let drawn = self
            .desktop
            .menu
            .as_ref()
            .or(self.desktop.closing_menu.as_ref());
        if let Some(area) = drawn.map(ContextMenu::area)
            && (active || changed)
        {
            self.damage_context_menu(area);
        }
        if self.desktop.menu.is_none() && !active {
            self.desktop.closing_menu = None;
        }
        let gliding = self.tick_desktop_glides(now, before);
        active || gliding || self.desktop.aim.is_holding()
    }

    /// Ends the context menu's fade and the icons' glides where they are
    /// heading.
    pub(super) fn finish_desktop_animations(&mut self) {
        self.desktop.aim.reset();
        self.desktop.menu_shown.finish();
        self.desktop.glides.clear();
        if self.desktop.menu.is_none() {
            self.desktop.closing_menu = None;
        }
    }

    fn damage_context_menu(&mut self, rect: Rect) {
        let area = rect.outset(SHADOW_EXTENT.max(MENU_SHADOW_EXTENT));
        let area = Rect::new_clamped(area.x(), area.y(), area.width(), area.height() + MENU_RISE);
        self.damage.add(area);
        if let Some(bar) = self.taskbar_bar()
            && area.intersect(bar).is_some()
        {
            self.damage.add(bar);
        }
    }

    /// A press on the open context menu: an item does what it says with
    /// the primary button, and the menu closes; `Open with` and `Sort by`
    /// open their submenus, whose items do what they say too.
    pub(super) fn press_context_menu(
        &mut self,
        (x, y): (i32, i32),
        button: MouseButton,
        now: Instant,
    ) -> Option<ShellAction> {
        // A press ends any aim at a submenu, as in Files.
        self.desktop.aim.reset();
        if button != MouseButton::Left {
            return None;
        }
        let menu = self.desktop.menu.as_ref()?;
        if menu.submenu().is_some_and(|submenu| submenu.contains(x, y)) {
            let index = menu.submenu_item_at(x, y)?;
            return self.choose_submenu(index);
        }
        let index = menu.item_at(x, y)?;
        self.run_menu_item(index, false, now)
    }

    /// Runs the menu's `index`th line, picked at `now`, opening its
    /// submenu with its first item lit when from the `keyboard`.
    fn run_menu_item(&mut self, index: usize, keyboard: bool, now: Instant) -> Option<ShellAction> {
        let menu = self.desktop.menu.clone()?;
        let Some(&MenuLine::Item(command)) = menu.lines.get(index) else {
            return None;
        };
        if command.opens_submenu() {
            self.set_menu_hover(Some(index));
            self.update_submenu(|submenu| submenu.open(keyboard));
            return None;
        }
        self.close_context_menu();
        if let MenuTarget::Window(_)
        | MenuTarget::Pinned(_)
        | MenuTarget::Taskbar
        | MenuTarget::App(_) = menu.target
        {
            return self.run_taskbar_command(command, menu.target, now);
        }
        let item = |name: &str| self.desktop_index(name);
        match (command, menu.target) {
            (MenuCommand::NewFolder, _) => Some(ShellAction::DesktopNewFolder),
            (MenuCommand::NewTextFile, _) => Some(ShellAction::DesktopNewTextFile),
            (MenuCommand::OpenInTerminal, MenuTarget::Desktop) => {
                Some(ShellAction::OpenTerminal(self.desktop.dir.clone()?))
            }
            (MenuCommand::OpenInTerminal, MenuTarget::Item(name)) => Some(
                ShellAction::OpenTerminal(self.desktop.dir.as_ref()?.join(name)),
            ),
            (MenuCommand::Properties, MenuTarget::Item(name)) => {
                Some(ShellAction::DesktopProperties(name))
            }
            (MenuCommand::CleanUp, _) => {
                self.clean_up_desktop();
                None
            }
            (MenuCommand::OpenInFiles, _) => {
                Some(ShellAction::OpenDesktopFolder(self.desktop.dir.clone()?))
            }
            (MenuCommand::Refresh, _) => Some(ShellAction::DesktopRefresh),
            (MenuCommand::Appearance, _) => Some(ShellAction::OpenSettings),
            (MenuCommand::Open, MenuTarget::Item(name)) => {
                item(&name).and_then(|index| self.open_desktop_item(index))
            }
            (MenuCommand::Rename, MenuTarget::Item(name)) => {
                self.begin_desktop_rename(&name);
                None
            }
            (MenuCommand::MoveToTrash, MenuTarget::Item(name)) => {
                let names = self.desktop_targets(&name);
                (!names.is_empty()).then_some(ShellAction::DesktopTrash(names))
            }
            (MenuCommand::Cut | MenuCommand::Copy, MenuTarget::Item(name)) => {
                let names = self.desktop_targets(&name);
                let cut = command == MenuCommand::Cut;
                (!names.is_empty()).then_some(ShellAction::DesktopCopy { names, cut })
            }
            (MenuCommand::Paste, _) => Some(ShellAction::DesktopPaste),
            (MenuCommand::EmptyTrash, target) => {
                self.open_context_menu(
                    menu.at,
                    vec![
                        vec![MenuLine::Caption(
                            "Permanently delete everything in the Trash?".to_owned(),
                        )],
                        vec![
                            MenuLine::Item(MenuCommand::ConfirmEmptyTrash),
                            MenuLine::Item(MenuCommand::Cancel),
                        ],
                    ],
                    target,
                    None,
                    true,
                );
                None
            }
            (MenuCommand::ConfirmEmptyTrash, _) => Some(ShellAction::EmptyTrash),
            _ => None,
        }
    }

    /// Chooses the submenu's `index`th line, and the menu closes: the
    /// icons sort in its order, or the taskbar moves to its edge; or the
    /// file opens with its app, or the app becomes the default for files
    /// of its type, where `Change default…` turns the submenu into that
    /// pick.
    fn choose_submenu(&mut self, index: usize) -> Option<ShellAction> {
        match self.desktop.menu.as_ref()?.submenu {
            Some(Submenu::SortBy(_)) => {
                let key = *SortKey::ALL.get(index)?;
                self.take_context_menu();
                self.sort_desktop(key);
                return None;
            }
            Some(Submenu::TaskbarPosition(..)) => {
                let position = *TASKBAR_POSITIONS.get(index)?;
                self.take_context_menu();
                if self.locked.taskbar {
                    return None;
                }
                return Some(ShellAction::SetTaskbarPosition(position));
            }
            Some(Submenu::OpenWith(_)) | None => {}
        }
        let choice = self.update_submenu(|submenu| match submenu {
            Submenu::OpenWith(open_with) => open_with.choose(index),
            Submenu::SortBy(_) | Submenu::TaskbarPosition(..) => None,
        })??;
        let menu = self.take_context_menu()?;
        let MenuTarget::Item(name) = menu.target else {
            return None;
        };
        let path = self.desktop.dir.as_ref()?.join(name);
        Some(match choice {
            Choice::Open(app_id) => ShellAction::OpenDesktopFileWith { path, app_id },
            Choice::SetDefault(app_id) => ShellAction::SetDesktopFileDefault { path, app_id },
        })
    }

    /// Changes the open menu's submenu with `change`, redrawing where it
    /// was and is when that changed it.
    fn update_submenu<R>(&mut self, change: impl FnOnce(&mut Submenu) -> R) -> Option<R> {
        let menu = self.desktop.menu.as_mut()?;
        let before = (menu.submenu.clone(), menu.submenu());
        let submenu = menu.submenu.as_mut()?;
        let result = change(submenu);
        // Picking a default shows other lines, sized again.
        let entries = submenu.entries(|index| index);
        let width = self.desktop.text.width(self.style.font.as_ref(), &entries);
        menu.submenu_width = width.min(menu.bounds.width());
        let after = menu.submenu();
        if before != (menu.submenu.clone(), after) {
            for card in [before.1, after].into_iter().flatten() {
                self.damage_context_menu(card);
            }
        }
        Some(result)
    }

    /// Whether `x`, `y` is on an item of the open context menu or its
    /// submenu.
    pub(super) fn context_menu_item_at(&self, x: i32, y: i32) -> bool {
        self.desktop.menu.as_ref().is_some_and(|menu| {
            menu.item_at(x, y).is_some() || menu.submenu_item_at(x, y).is_some()
        })
    }

    /// Lights the context menu's item under the pointer, moved there at
    /// `now`; off its items, the lit one stays, as in Files. An item with a
    /// submenu opens it, which stays open while the pointer is on either
    /// or on its way from one to the other, and any other item shuts it.
    pub(super) fn hover_context_menu(&mut self, x: i32, y: i32, now: Instant) {
        let Some(menu) = &self.desktop.menu else {
            return;
        };
        let submenu = menu.submenu();
        match submenu {
            Some(submenu) if submenu.contains(x, y) => {
                self.desktop.aim.reset();
                if let Some(index) = menu.submenu_item_at(x, y) {
                    self.update_submenu(|submenu| submenu.hover(index));
                }
                return;
            }
            Some(submenu) if self.desktop.aim.heads_for((x, y), submenu, now) => {
                self.animating = true;
                return;
            }
            _ => {}
        }
        self.hover_menu_item(x, y);
        let opened = self.desktop.menu.as_ref().and_then(ContextMenu::submenu);
        match (submenu, opened) {
            // A move toward the submenu just opened starts here.
            (None, Some(_)) => self.desktop.aim.start((x, y), now),
            (_, None) => self.desktop.aim.reset(),
            (Some(_), Some(_)) => {}
        }
    }

    /// Lights the context menu's item at `x`, `y`, opening or shutting the
    /// submenu.
    fn hover_menu_item(&mut self, x: i32, y: i32) {
        let Some(menu) = &self.desktop.menu else {
            return;
        };
        let Some(hovered) = menu.item_at(x, y) else {
            return;
        };
        let on_submenu = menu.submenu_line() == Some(hovered);
        self.set_menu_hover(Some(hovered));
        self.update_submenu(|submenu| {
            if on_submenu {
                submenu.open(false);
            } else {
                submenu.close();
            }
        });
    }

    fn set_menu_hover(&mut self, hovered: Option<usize>) {
        let Some(menu) = &mut self.desktop.menu else {
            return;
        };
        if menu.hovered == hovered {
            return;
        }
        let old = std::mem::replace(&mut menu.hovered, hovered);
        let rows: Vec<Rect> = [old, hovered]
            .into_iter()
            .flatten()
            .filter_map(|index| menu.row(index))
            .collect();
        for row in rows {
            self.damage.add(row);
        }
    }

    /// Scrolls the open submenu when `(x, y)` is over it.
    pub(super) fn scroll_context_menu(&mut self, x: i32, y: i32, delta: i32) {
        let Some(card) = self
            .desktop
            .menu
            .as_ref()
            .and_then(ContextMenu::submenu)
            .filter(|card| card.contains(x, y))
        else {
            return;
        };
        self.update_submenu(|submenu| submenu.scroll(delta, card.height()));
    }

    /// A key while a context menu is open: the arrows move through its
    /// items, past its captions and dividers, `Enter` picks one and
    /// `Escape` closes it. On an item with a submenu, the right arrow or
    /// `Enter` opens it, where the keys go until the left arrow shuts it.
    pub(super) fn context_menu_key(&mut self, code: &str, now: Instant) -> Option<ShellAction> {
        self.desktop.menu.as_ref()?;
        self.desktop.aim.reset();
        let menu = self.desktop.menu.as_ref()?;
        let enter = matches!(code, "Enter" | "NumpadEnter");
        let down = code == "ArrowDown";
        if let Some(submenu) = menu.submenu.as_ref().filter(|submenu| submenu.is_focused()) {
            let hovered = submenu.hovered();
            match code {
                "Escape" => self.close_context_menu(),
                "ArrowLeft" => {
                    self.update_submenu(Submenu::close);
                }
                "ArrowDown" | "ArrowUp" => {
                    let height = menu.submenu().map_or(0, Rect::height);
                    self.update_submenu(|submenu| {
                        submenu.step(down);
                        if height > 0 {
                            submenu.keep_hovered_in_view(height);
                        }
                    });
                }
                _ if enter => return self.choose_submenu(hovered?),
                _ => {}
            }
            return None;
        }
        let items: Vec<usize> = menu.items().collect();
        let hovered = menu.hovered;
        let on_submenu = hovered.is_some() && hovered == menu.submenu_line();
        match code {
            "Escape" => self.close_context_menu(),
            "ArrowDown" | "ArrowUp" => {
                self.set_menu_hover(menu_step(&items, hovered, down));
                self.update_submenu(Submenu::close);
            }
            "ArrowRight" if on_submenu => {
                self.update_submenu(|submenu| submenu.open(true));
            }
            _ if enter => return self.run_menu_item(hovered?, true, now),
            _ => {}
        }
        None
    }

    /// Forgets the desktop's gestures when someone else takes over.
    pub(super) fn reset_desktop_input(&mut self) {
        self.close_desktop_properties();
        self.close_context_menu();
        self.cancel_rename();
        self.desktop.last_click = None;
    }

    // ---- Layout and damage -------------------------------------------------

    /// The `index`th icon's name box, centered on its label's first line.
    fn rename_rect(&self, index: usize) -> Option<Rect> {
        let tile = self.desktop_tile(index)?;
        Some(Rect::new_clamped(
            tile.x() + RENAME_INSET,
            tile.y() + DESKTOP_LABEL_TOP + DESKTOP_LINE / 2 - RENAME_HEIGHT / 2 + RENAME_DROP,
            tile.width() - 2 * RENAME_INSET,
            RENAME_HEIGHT,
        ))
    }

    pub(super) fn damage_desktop_item(&mut self, index: usize) {
        if let Some(tile) = self.desktop_tile(index) {
            self.damage.add(tile);
        }
        if let Some(drawn) = self.desktop_drawn_tile(index) {
            self.damage.add(drawn);
        }
    }

    /// Redraws every visible icon, each on its own, as when their
    /// pictures' thumbnails are made.
    pub fn damage_desktop(&mut self) {
        for index in 0..self.desktop_items().len() {
            self.damage_desktop_item(index);
        }
    }
}

#[cfg(test)]
mod tests;
