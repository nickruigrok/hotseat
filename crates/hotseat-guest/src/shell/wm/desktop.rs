//! The desktop under the windows: the icons of `Desktop` in a grid from
//! the work area's top-left corner, down then across, selected, opened,
//! renamed in place and deleted with the pointer and the keyboard; and the
//! context menus of the desktop, its icons and the Start menu's apps.

use std::collections::VecDeque;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::Instant;

use hotseat_proto::MouseButton;

use super::{DOUBLE_CLICK, Hit, Hover, SHADOW_EXTENT, ShellAction, WindowManager, typed_char};
use crate::apps::AppEntry;
use crate::damage::Rect;
use crate::mime::{self, FileHandler, MimeApps};
use crate::shell::desktop::{DesktopItem, DesktopKind};
use crate::shell::text::TextRenderer;
use crate::ui::draw::FOCUS_HALO;
use crate::ui::icons::AppIcon;
use crate::ui::motion::{FAST, Tween};
use crate::ui::open_with::{self, Choice, OpenWith, SubmenuAim};
use crate::ui::text_field::TextField;
use crate::ui::tokens::{CARD_INSET, MENU_RISE};
use crate::ui::widgets::{
    MENU_PADDING, MENU_SHADOW_EXTENT, MENU_WIDTH, MenuEntry, MenuItem, MenuLineKind,
    menu_card_rect, menu_heights, menu_row_rect, menu_row_rect_scrolled, menu_step, menu_width_by,
    submenu_card_rect,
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
/// The box a name is edited in, centered on the label's first line, inset
/// from its tile's sides so its focus halo stays inside the tile.
const RENAME_HEIGHT: i32 = 24;
const RENAME_INSET: i32 = FOCUS_HALO;
/// How far the name box sits below the label's line, clear of the icon's
/// selection plate.
const RENAME_DROP: i32 = 2;

/// The desktop's own state in the window manager.
#[derive(Debug)]
pub(super) struct Desktop {
    /// The folder shown, once the compositor has one.
    dir: Option<PathBuf>,
    items: Vec<DesktopItem>,
    /// The selected icon, by its file name, so it stays selected when the
    /// folder is listed again.
    selected: Option<String>,
    rename: Option<Rename>,
    menu: Option<ContextMenu>,
    /// The menu just closed, kept only while it fades out, and how shown
    /// the menu is, from 0 to 1.
    closing_menu: Option<ContextMenu>,
    menu_shown: Tween,
    /// The pointer on its way to the open `Open with` submenu.
    aim: SubmenuAim,
    /// What menus' text is measured with, to size their cards.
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
            selected: None,
            rename: None,
            menu: None,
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
    /// Opens the desktop's folder in Files.
    OpenInFiles,
    /// Lists the desktop's folder again.
    Refresh,
    /// Opens the icon.
    Open,
    /// Shows the apps that open the icon's file in a submenu.
    OpenWith,
    /// Edits the icon's name in place.
    Rename,
    /// Moves what the icon is to the Trash.
    MoveToTrash,
    /// Puts a shortcut to a Start menu app on the desktop.
    AddToDesktop,
    /// Deletes what the icon is for good, once asked.
    ConfirmDelete,
    /// Asks to delete everything in the Trash for good.
    EmptyTrash,
    /// Deletes everything in the Trash for good, once asked.
    ConfirmEmptyTrash,
    /// Keeps it.
    Cancel,
}

impl MenuCommand {
    /// What the item says.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::NewFolder => "New folder",
            Self::OpenInFiles => "Open in Files",
            Self::Refresh => "Refresh",
            Self::Open => "Open",
            Self::OpenWith => open_with::OPEN_WITH,
            Self::Rename => "Rename",
            Self::MoveToTrash => "Move to Trash",
            Self::ConfirmDelete => "Delete",
            Self::EmptyTrash | Self::ConfirmEmptyTrash => "Empty Trash",
            Self::AddToDesktop => "Add to Desktop",
            Self::Cancel => "Cancel",
        }
    }

    /// Its key, shown muted on the right, as Files shows it.
    #[must_use]
    pub const fn shortcut(self) -> Option<&'static str> {
        match self {
            Self::NewFolder => Some("Ctrl+Shift+N"),
            Self::Refresh => Some("F5"),
            Self::Open | Self::ConfirmDelete | Self::ConfirmEmptyTrash => Some("Enter"),
            Self::Rename => Some("F2"),
            Self::MoveToTrash => Some("Del"),
            Self::Cancel => Some("Esc"),
            Self::OpenInFiles | Self::OpenWith | Self::AddToDesktop | Self::EmptyTrash => None,
        }
    }

    /// Whether it destroys something.
    #[must_use]
    pub const fn danger(self) -> bool {
        matches!(
            self,
            Self::ConfirmDelete | Self::EmptyTrash | Self::ConfirmEmptyTrash
        )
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
                submenu: *command == MenuCommand::OpenWith,
                action: index,
            }),
            Self::Caption(text) => MenuEntry::Caption(text),
            Self::Divider => MenuEntry::Divider,
        }
    }
}

/// What sizes menu cards to their text: the theme's font, as the shell
/// renderer draws it, loaded when a menu first opens and again when the
/// theme's font changes; or a font the caller chose, as it chose the
/// renderer's.
#[derive(Debug)]
enum MenuText {
    Unloaded,
    Themed(Option<String>, TextRenderer),
    Fixed(TextRenderer),
}

impl MenuText {
    /// A menu card's width for `entries`, measured in `font` unless fixed.
    fn width(&mut self, font: Option<&String>, entries: &[MenuEntry<'_, usize>]) -> i32 {
        if !matches!(self, Self::Fixed(_))
            && !matches!(self, Self::Themed(loaded, _) if loaded.as_ref() == font)
        {
            *self = Self::Themed(font.cloned(), TextRenderer::new(font.map(String::as_str)));
        }
        let (Self::Themed(_, text) | Self::Fixed(text)) = self else {
            return MENU_WIDTH.0;
        };
        menu_width_by(entries, |label, style| text.label_width(label, style))
    }
}

/// What a context menu was opened on.
#[derive(Debug, Clone, PartialEq)]
enum MenuTarget {
    Desktop,
    Item(String),
    App(AppEntry),
}

/// An open context menu, or a delete's confirmation: a card of lines in
/// groups at the pointer, kept in the work area, and a file's `Open with`
/// submenu beside it.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextMenu {
    /// The card.
    pub rect: Rect,
    /// Its lines, top to bottom.
    pub lines: Vec<MenuLine>,
    /// The item the pointer or the arrow keys are on, by its line.
    pub hovered: Option<usize>,
    /// The submenu of the apps that open the file it is on, if any, and
    /// its card's width.
    pub open_with: Option<OpenWith>,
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

    /// The open `Open with` submenu's card, beside its item's row.
    #[must_use]
    pub fn submenu(&self) -> Option<Rect> {
        let open_with = self
            .open_with
            .as_ref()
            .filter(|open_with| open_with.is_open())?;
        let line = self.open_with_line()?;
        Some(submenu_card_rect(
            self.rect,
            self.row(line)?,
            self.bounds,
            self.submenu_width,
            &open_with.heights(),
        ))
    }

    /// The open submenu's `index`th line's visible row, when it is an item.
    #[must_use]
    pub fn submenu_item(&self, index: usize) -> Option<Rect> {
        let open_with = self.open_with.as_ref()?;
        let entries = open_with.entries(|index| index);
        matches!(entries.get(index), Some(MenuEntry::Item(_)))
            .then(|| {
                menu_row_rect_scrolled(
                    self.submenu()?,
                    &menu_heights(&entries),
                    index,
                    open_with.scroll_offset(),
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

    /// The line of its `Open with` item.
    fn open_with_line(&self) -> Option<usize> {
        self.lines
            .iter()
            .position(|line| *line == MenuLine::Item(MenuCommand::OpenWith))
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
        let count = self.open_with.as_ref()?.heights().len();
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
}

impl WindowManager {
    // ---- State the compositor and the renderer read ---------------------

    /// Shows the icons of `items`, in `dir`: the selection, a rename and a
    /// menu stay while what they are on does.
    pub fn set_desktop(&mut self, dir: PathBuf, items: Vec<DesktopItem>) {
        if self.desktop.dir.as_ref() == Some(&dir) && self.desktop.items == items {
            return;
        }
        self.damage_desktop();
        self.desktop.dir = Some(dir);
        self.desktop.items = items;
        self.show_handler_icons();
        let listed = |name: &str, items: &[DesktopItem]| items.iter().any(|item| item.name == name);
        let desktop = &mut self.desktop;
        if desktop
            .selected
            .as_deref()
            .is_some_and(|name| !listed(name, &desktop.items))
        {
            desktop.selected = None;
        }
        if desktop
            .rename
            .as_ref()
            .is_some_and(|rename| !listed(&rename.name, &desktop.items))
        {
            desktop.rename = None;
        }
        if let Some(ContextMenu {
            target: MenuTarget::Item(name),
            ..
        }) = &desktop.menu
            && !listed(name, &desktop.items)
        {
            self.close_context_menu();
        }
        self.desktop.last_click = None;
        self.clamp_desktop_scroll();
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

    /// The icons, in the grid's order.
    #[must_use]
    pub fn desktop_items(&self) -> &[DesktopItem] {
        if self.desktop_active() {
            &self.desktop.items
        } else {
            &[]
        }
    }

    /// All scanned desktop items, even when hidden in borderless mode, so
    /// desktop change detection compares against the exact last scan.
    #[must_use]
    pub fn stored_desktop_items(&self) -> &[DesktopItem] {
        &self.desktop.items
    }

    /// The icon the `index`th icon's page shows: its file's default app's,
    /// when that isn't the browser ([`mime::document_app_for`]).
    #[must_use]
    pub fn desktop_handler_icon(&self, index: usize) -> Option<&AppIcon> {
        self.desktop_items().get(index)?;
        self.desktop.handler_icons.get(index)?.as_ref()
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

    /// The `index`th icon's tile: down the work area's left column first,
    /// then across, shifted by the current scroll column; `None` when the
    /// icon sits in a column off screen.
    #[must_use]
    pub fn desktop_tile(&self, index: usize) -> Option<Rect> {
        if index >= self.desktop_items().len() {
            return None;
        }
        let rows = usize::try_from(self.desktop_rows()).ok()?;
        let (column, row) = (index / rows, index % rows);
        let visible = self.desktop_columns();
        if column < self.desktop.scroll_column || column >= self.desktop.scroll_column + visible {
            return None;
        }
        let shown = i32::try_from(column - self.desktop.scroll_column).ok()?;
        let row = i32::try_from(row).ok()?;
        let work = self.work_area();
        Some(Rect::new_clamped(
            work.x() + DESKTOP_MARGIN + shown * (DESKTOP_TILE_WIDTH + DESKTOP_GAP),
            work.y() + DESKTOP_MARGIN + row * (DESKTOP_TILE_HEIGHT + DESKTOP_GAP),
            DESKTOP_TILE_WIDTH,
            DESKTOP_TILE_HEIGHT,
        ))
    }

    /// How many icon columns fit inside the work area at once.
    fn desktop_columns(&self) -> usize {
        let work = self.work_area();
        let room = work.width() - 2 * DESKTOP_MARGIN + DESKTOP_GAP;
        let step = DESKTOP_TILE_WIDTH + DESKTOP_GAP;
        usize::try_from((room / step).max(1)).unwrap_or(1)
    }

    fn max_desktop_scroll(&self) -> usize {
        let count = self.desktop_items().len();
        let rows = usize::try_from(self.desktop_rows()).unwrap_or(1);
        let total_columns = count.div_ceil(rows);
        total_columns.saturating_sub(self.desktop_columns())
    }

    pub(super) fn clamp_desktop_scroll(&mut self) {
        let clamped = self.desktop.scroll_column.min(self.max_desktop_scroll());
        if clamped != self.desktop.scroll_column {
            self.damage_desktop();
            self.desktop.scroll_column = clamped;
            self.damage_desktop();
        }
        if let Some(name) = self
            .desktop
            .rename
            .as_ref()
            .map(|rename| rename.name.clone())
        {
            let index = self
                .desktop_items()
                .iter()
                .position(|item| item.name == name);
            if let Some(index) = index {
                self.reveal_desktop_item(index);
            }
            if self.desktop_rename().is_none() {
                let action = self.commit_rename();
                self.defer_action(action);
            }
        }
    }

    fn reveal_desktop_item(&mut self, index: usize) {
        let rows = usize::try_from(self.desktop_rows()).unwrap_or(1);
        let column = index / rows;
        let visible = self.desktop_columns();
        let next = if column < self.desktop.scroll_column {
            column
        } else if column >= self.desktop.scroll_column + visible {
            column + 1 - visible
        } else {
            return;
        };
        let next = next.min(self.max_desktop_scroll());
        if next != self.desktop.scroll_column {
            self.damage_desktop();
            self.desktop.scroll_column = next;
            self.damage_desktop();
            let (x, y) = self.pointer;
            if self.drag.is_none() {
                let hit = self.hit_test(x, y);
                self.update_hover(hit);
            }
        }
    }

    /// Scrolls the desktop grid one column forward or backward when there
    /// are more columns than fit on screen.
    pub(super) fn scroll_desktop(&mut self, forward: bool) {
        self.close_context_menu();
        if self.desktop.rename.is_some() {
            let action = self.commit_rename();
            self.defer_action(action);
        }
        let next = if forward {
            (self.desktop.scroll_column + 1).min(self.max_desktop_scroll())
        } else {
            self.desktop.scroll_column.saturating_sub(1)
        };
        if next != self.desktop.scroll_column {
            self.damage_desktop();
            self.desktop.scroll_column = next;
            self.damage_desktop();
            let (x, y) = self.pointer;
            if self.drag.is_none() {
                let hit = self.hit_test(x, y);
                self.update_hover(hit);
            }
        }
    }

    /// The selected icon.
    #[must_use]
    pub fn desktop_selected(&self) -> Option<usize> {
        let name = self.desktop.selected.as_deref()?;
        self.desktop_items()
            .iter()
            .position(|item| item.name == name)
    }

    /// The icon being renamed, the box its name is edited in, and the
    /// name as edited so far.
    #[must_use]
    pub fn desktop_rename(&self) -> Option<(usize, Rect, &TextField)> {
        let rename = self.desktop.rename.as_ref()?;
        let index = self
            .desktop_items()
            .iter()
            .position(|item| item.name == rename.name)?;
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
    /// folder whose icon is there; `None` when something else is there.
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
                } else {
                    DesktopDrop::Desktop
                })
            }
            _ => None,
        }
    }

    /// Selects the icon called `name`, as after it was made or renamed.
    pub fn select_desktop_item(&mut self, name: &str) {
        if self.desktop_items().iter().any(|item| item.name == name) {
            self.select_desktop(Some(name.to_owned()));
        }
    }

    /// Selects the icon called `name` and edits its name in place, the
    /// part before its extension selected; shortcuts keep their names.
    pub fn begin_desktop_rename(&mut self, name: &str) {
        let Some(index) = self
            .desktop_items()
            .iter()
            .position(|item| item.name == name)
        else {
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

    /// The selected icon's file name, if one is selected.
    #[must_use]
    pub fn desktop_selected_name(&self) -> Option<&str> {
        self.desktop.selected.as_deref()
    }

    /// A rename a press elsewhere committed, to carry out besides what the
    /// press did.
    pub fn take_deferred_action(&mut self) -> Option<ShellAction> {
        self.desktop.deferred.pop_front()
    }

    fn defer_action(&mut self, action: Option<ShellAction>) {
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
        if let Some(index) = self.desktop_selected() {
            self.damage_desktop_item(index);
        }
    }

    /// A window takes the keyboard: a rename in progress is committed.
    pub(super) fn leave_desktop(&mut self) {
        let was_focused = self.desktop.focused || self.focused().is_none();
        self.desktop.focused = false;
        if was_focused {
            // The selection turns neutral.
            if let Some(index) = self.desktop_selected() {
                self.damage_desktop_item(index);
            }
            if self.desktop.rename.is_some() {
                let action = self.commit_rename();
                self.defer_action(action);
            }
        }
    }

    /// A press that reached the desktop: its icon, or the desktop around
    /// them.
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
        self.select_desktop(item.as_ref().map(|item| item.name.clone()));
        match button {
            MouseButton::Right => {
                let item_line = |command| vec![MenuLine::Item(command)];
                let (groups, target, open_with) = match item {
                    Some(DesktopItem {
                        name,
                        kind: DesktopKind::Trash { full },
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
                        let mut open_with = None;
                        if matches!(item.kind, DesktopKind::File(_))
                            && let Some(dir) = &self.desktop.dir
                        {
                            let path = dir.join(&item.name);
                            let apps = self.file_handlers(&path);
                            open_with = OpenWith::new(
                                &path,
                                apps.into_iter().map(FileHandler::from).collect(),
                            );
                        }
                        if open_with.is_some() {
                            open.push(MenuLine::Item(MenuCommand::OpenWith));
                        }
                        (vec![open, change], MenuTarget::Item(item.name), open_with)
                    }
                    None => (
                        vec![
                            item_line(MenuCommand::NewFolder),
                            vec![
                                MenuLine::Item(MenuCommand::OpenInFiles),
                                MenuLine::Item(MenuCommand::Refresh),
                            ],
                        ],
                        MenuTarget::Desktop,
                        None,
                    ),
                };
                self.open_context_menu((x, y), groups, target, open_with, false);
                None
            }
            MouseButton::Left => {
                let Some(index) = index else {
                    self.desktop.last_click = None;
                    return None;
                };
                let double = self.desktop.last_click.take().is_some_and(|(at, last)| {
                    last == index && now.saturating_duration_since(at) <= DOUBLE_CLICK
                });
                if double {
                    return self.open_desktop_item(index);
                }
                self.desktop.last_click = Some((now, index));
                None
            }
            MouseButton::Middle => None,
        }
    }

    /// A press while a name is edited or a context menu is open: the box
    /// the name is edited in keeps it, and the menu takes it; anywhere
    /// else it commits the name and closes the menu, and goes on to do
    /// what it does.
    pub(super) fn press_desktop_popups(
        &mut self,
        hit: Hit,
        (x, y): (i32, i32),
        button: MouseButton,
    ) -> ControlFlow<Option<ShellAction>> {
        if self.desktop.rename.is_some() {
            if self
                .desktop_rename()
                .is_some_and(|(_, field, _)| field.contains(x, y))
            {
                return ControlFlow::Break(None);
            }
            let action = self.commit_rename();
            self.defer_action(action);
        }
        if self.desktop.menu.is_some() {
            if hit == Hit::ContextMenu {
                return ControlFlow::Break(self.press_context_menu(x, y, button));
            }
            self.close_context_menu();
        }
        ControlFlow::Continue(())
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

    /// A key while the desktop has the keyboard: the arrows move the
    /// selection through the grid, `Enter` opens it, `F2` renames it,
    /// `Delete` moves it to the Trash, `Shift+Delete` asks to delete it
    /// for good and `Escape` clears it; `Ctrl+Shift+N`
    /// makes a folder and `F5` or `Ctrl+R` lists the folder again, the
    /// keys its menus show. While a name is edited, keys edit it.
    pub(super) fn desktop_key(&mut self, code: &str, keysym: u32) -> Option<ShellAction> {
        if self.desktop.rename.is_some() {
            return self.rename_key(code, keysym);
        }
        let modifiers = self.modifiers;
        let (ctrl, shift) = (modifiers.ctrl.held(), modifiers.shift.held());
        if modifiers.alt.held() || modifiers.logo.held() {
            return None;
        }
        match code {
            "KeyN" if ctrl && shift => return Some(ShellAction::DesktopNewFolder),
            "KeyR" if ctrl && !shift => return Some(ShellAction::DesktopRefresh),
            _ if ctrl => return None,
            "F5" => return Some(ShellAction::DesktopRefresh),
            _ => {}
        }
        match code {
            "ArrowUp" | "ArrowDown" | "ArrowLeft" | "ArrowRight" => {
                self.move_desktop_selection(code);
                None
            }
            "Enter" | "NumpadEnter" => self
                .desktop_selected()
                .and_then(|index| self.open_desktop_item(index)),
            "F2" => {
                if let Some(name) = self.desktop.selected.clone() {
                    self.begin_desktop_rename(&name);
                }
                None
            }
            "Delete" => {
                let index = self.desktop_selected()?;
                let item = self.desktop.items.get(index)?;
                if item.is_trash() {
                    return None;
                }
                let name = item.name.clone();
                if !shift {
                    return Some(ShellAction::DesktopTrash(name));
                }
                self.reveal_desktop_item(index);
                // Beside the tile, clear of its icon and label.
                let tile = self.desktop_tile(index)?;
                self.confirm_desktop_delete((tile.right() + MENU_PADDING, tile.y()), name);
                None
            }
            "Escape" => {
                self.select_desktop(None);
                None
            }
            _ => None,
        }
    }

    /// Edits the name being renamed: `Enter` commits it and `Escape`
    /// gives up; the rest edit the text.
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
        let rect = self.desktop_rename().map(|(_, rect, _)| rect);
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

    /// Moves the selection a tile up, down, left or right, stopping at the
    /// grid's edges; with nothing selected, it starts at the first icon.
    fn move_desktop_selection(&mut self, code: &str) {
        let count = self.desktop_items().len();
        if count == 0 {
            return;
        }
        let rows = usize::try_from(self.desktop_rows()).unwrap_or(1);
        let next = self.desktop_selected().map_or(0, |index| match code {
            "ArrowUp" if index % rows > 0 => index - 1,
            "ArrowDown" if (index + 1) % rows > 0 && index + 1 < count => index + 1,
            "ArrowLeft" if index >= rows => index - rows,
            "ArrowRight" if index + rows < count => index + rows,
            _ => index,
        });
        let name = self.desktop.items.get(next).map(|item| item.name.clone());
        self.select_desktop(name);
    }

    fn select_desktop(&mut self, name: Option<String>) {
        if self.desktop.selected == name {
            if let Some(index) = self.desktop_selected() {
                self.reveal_desktop_item(index);
            }
            return;
        }
        if let Some(index) = self.desktop_selected() {
            self.damage_desktop_item(index);
        }
        self.desktop.selected = name;
        if let Some(index) = self.desktop_selected() {
            self.reveal_desktop_item(index);
            self.damage_desktop_item(index);
        }
    }

    // ---- Context menus -----------------------------------------------------

    /// Opens a context menu of `groups` of lines at `at`, a divider
    /// between groups, as wide as its text needs within the menus' widths
    /// and flipped to end at `at` when it would cross the work area's
    /// edge, with the file's `open_with` submenu when it has one; its
    /// first item lit when `highlight_first`.
    fn open_context_menu(
        &mut self,
        at: (i32, i32),
        groups: Vec<Vec<MenuLine>>,
        target: MenuTarget,
        open_with: Option<OpenWith>,
        highlight_first: bool,
    ) {
        self.close_context_menu();
        let lines = grouped(groups);
        let work = self.work_area();
        let entries: Vec<MenuEntry<'_, usize>> = (0..)
            .zip(&lines)
            .map(|(index, line)| line.entry(index))
            .collect();
        let font = self.style.font.as_ref();
        let width = self.desktop.text.width(font, &entries).min(work.width());
        let submenu_width = open_with.as_ref().map_or(0, |open_with| {
            let entries = open_with.entries(|index| index);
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
            open_with,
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

    /// Asks before deleting the icon called `name` for good, in a menu at
    /// `at` whose `Delete` is lit, as Files asks.
    fn confirm_desktop_delete(&mut self, at: (i32, i32), name: String) {
        let label = self
            .desktop
            .items
            .iter()
            .find(|item| item.name == name)
            .map_or(name.as_str(), DesktopItem::label);
        let question = format!("Permanently delete \"{label}\"?");
        self.open_context_menu(
            at,
            vec![
                vec![MenuLine::Caption(question)],
                vec![
                    MenuLine::Item(MenuCommand::ConfirmDelete),
                    MenuLine::Item(MenuCommand::Cancel),
                ],
            ],
            MenuTarget::Item(name),
            None,
            true,
        );
    }

    /// Opens the Start menu app's context menu at `x`, `y`.
    pub(super) fn open_app_menu(&mut self, (x, y): (i32, i32), app: AppEntry) {
        if self.desktop.dir.is_some() {
            self.open_context_menu(
                (x, y),
                vec![vec![MenuLine::Item(MenuCommand::AddToDesktop)]],
                MenuTarget::App(app),
                None,
                false,
            );
        }
    }

    pub(super) fn close_context_menu(&mut self) {
        self.take_context_menu();
    }

    /// Sizes menus to their text in `text`'s font, whatever the theme's,
    /// as [`crate::shell::render::ShellRenderer::with_text`] draws them.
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

    /// Moves the context menu's fade on to `now` from the tick `before`,
    /// redrawing it while it runs and on the frame it ends; whether it
    /// still runs.
    pub(super) fn tick_desktop(&mut self, now: Instant, before: Instant) -> bool {
        if let Some((x, y)) = self.desktop.aim.take_expired(now) {
            self.hover_menu_item(x, y);
        }
        let before = self.desktop.menu_shown.is_active(before);
        let target = if self.desktop.menu.is_some() {
            1.0
        } else {
            0.0
        };
        self.desktop.menu_shown.retarget(target, now, FAST);
        let active = self.desktop.menu_shown.is_active(now);
        let drawn = self
            .desktop
            .menu
            .as_ref()
            .or(self.desktop.closing_menu.as_ref());
        if let Some(area) = drawn.map(ContextMenu::area)
            && (active || before)
        {
            self.damage_context_menu(area);
        }
        if self.desktop.menu.is_none() && !active {
            self.desktop.closing_menu = None;
        }
        active || self.desktop.aim.is_holding()
    }

    /// Ends the context menu's fade where it is heading.
    pub(super) fn finish_desktop_animations(&mut self) {
        self.desktop.aim.reset();
        self.desktop.menu_shown.finish();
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
    /// the primary button, and the menu closes; `Open with` opens its
    /// submenu, whose items do what they say too.
    pub(super) fn press_context_menu(
        &mut self,
        x: i32,
        y: i32,
        button: MouseButton,
    ) -> Option<ShellAction> {
        if button != MouseButton::Left {
            return None;
        }
        let menu = self.desktop.menu.as_ref()?;
        if menu.submenu().is_some_and(|submenu| submenu.contains(x, y)) {
            let index = menu.submenu_item_at(x, y)?;
            return self.choose_open_with(index);
        }
        let index = menu.item_at(x, y)?;
        self.run_menu_item(index, false)
    }

    /// Runs the menu's `index`th line, opening the `Open with` submenu
    /// with its first item lit when from the `keyboard`.
    fn run_menu_item(&mut self, index: usize, keyboard: bool) -> Option<ShellAction> {
        let menu = self.desktop.menu.clone()?;
        let Some(&MenuLine::Item(command)) = menu.lines.get(index) else {
            return None;
        };
        if command == MenuCommand::OpenWith {
            self.set_menu_hover(Some(index));
            self.update_open_with(|open_with| open_with.open(keyboard));
            return None;
        }
        self.close_context_menu();
        let item = |name: &str| {
            self.desktop_items()
                .iter()
                .position(|item| item.name == name)
        };
        match (command, menu.target) {
            (MenuCommand::NewFolder, _) => Some(ShellAction::DesktopNewFolder),
            (MenuCommand::OpenInFiles, _) => {
                Some(ShellAction::OpenDesktopFolder(self.desktop.dir.clone()?))
            }
            (MenuCommand::Refresh, _) => Some(ShellAction::DesktopRefresh),
            (MenuCommand::Open, MenuTarget::Item(name)) => {
                item(&name).and_then(|index| self.open_desktop_item(index))
            }
            (MenuCommand::Rename, MenuTarget::Item(name)) => {
                self.begin_desktop_rename(&name);
                None
            }
            (MenuCommand::MoveToTrash, MenuTarget::Item(name)) => {
                Some(ShellAction::DesktopTrash(name))
            }
            (MenuCommand::ConfirmDelete, MenuTarget::Item(name)) => {
                Some(ShellAction::DesktopDelete(name))
            }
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
            (MenuCommand::AddToDesktop, MenuTarget::App(app)) => {
                Some(ShellAction::AddToDesktop(app))
            }
            _ => None,
        }
    }

    /// Chooses the `Open with` submenu's `index`th line: the file opens
    /// with its app, or the app becomes the default for files of its type,
    /// and the menu closes; `Change default…` turns the submenu into that
    /// pick.
    fn choose_open_with(&mut self, index: usize) -> Option<ShellAction> {
        let choice = self.update_open_with(|open_with| open_with.choose(index))??;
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

    /// Changes the open menu's `Open with` submenu with `change`, redrawing
    /// where it was and is when that changed it.
    fn update_open_with<R>(&mut self, change: impl FnOnce(&mut OpenWith) -> R) -> Option<R> {
        let menu = self.desktop.menu.as_mut()?;
        let before = (menu.open_with.clone(), menu.submenu());
        let open_with = menu.open_with.as_mut()?;
        let result = change(open_with);
        // Picking a default shows other lines, sized again.
        let entries = open_with.entries(|index| index);
        let width = self.desktop.text.width(self.style.font.as_ref(), &entries);
        menu.submenu_width = width.min(menu.bounds.width());
        let after = menu.submenu();
        if before != (menu.open_with.clone(), after) {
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
    /// `now`; off its items, the lit one stays, as in Files. `Open with`
    /// opens its submenu, which stays open while the pointer is on either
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
                    self.update_open_with(|open_with| open_with.hover(index));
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
    /// `Open with` submenu.
    fn hover_menu_item(&mut self, x: i32, y: i32) {
        let Some(menu) = &self.desktop.menu else {
            return;
        };
        let Some(hovered) = menu.item_at(x, y) else {
            return;
        };
        let on_open_with = menu.open_with_line() == Some(hovered);
        self.set_menu_hover(Some(hovered));
        self.update_open_with(|open_with| {
            if on_open_with {
                open_with.open(false);
            } else {
                open_with.close();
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

    /// Scrolls the open `Open with` submenu when `(x, y)` is over it.
    pub(super) fn scroll_context_menu(&mut self, x: i32, y: i32, delta: i32) {
        let Some(submenu) = self
            .desktop
            .menu
            .as_ref()
            .and_then(ContextMenu::submenu)
            .filter(|submenu| submenu.contains(x, y))
        else {
            return;
        };
        self.update_open_with(|open_with| open_with.scroll(delta, submenu.height()));
    }

    /// A key while a context menu is open: the arrows move through its
    /// items, past its captions and dividers, `Enter` picks one and
    /// `Escape` closes it. On `Open with`, the right arrow or `Enter`
    /// opens its submenu, where the keys go until the left arrow shuts it.
    pub(super) fn context_menu_key(&mut self, code: &str) -> Option<ShellAction> {
        self.desktop.menu.as_ref()?;
        self.desktop.aim.reset();
        let menu = self.desktop.menu.as_ref()?;
        let enter = matches!(code, "Enter" | "NumpadEnter");
        let down = code == "ArrowDown";
        if let Some(open_with) = menu
            .open_with
            .as_ref()
            .filter(|open_with| open_with.is_focused())
        {
            let hovered = open_with.hovered();
            match code {
                "Escape" => self.close_context_menu(),
                "ArrowLeft" => {
                    self.update_open_with(OpenWith::close);
                }
                "ArrowDown" | "ArrowUp" => {
                    let height = menu.submenu().map_or(0, Rect::height);
                    self.update_open_with(|open_with| {
                        open_with.step(down);
                        if height > 0 {
                            open_with.keep_hovered_in_view(height);
                        }
                    });
                }
                _ if enter => return self.choose_open_with(hovered?),
                _ => {}
            }
            return None;
        }
        let items: Vec<usize> = menu.items().collect();
        let hovered = menu.hovered;
        let on_open_with = hovered.is_some() && hovered == menu.open_with_line();
        match code {
            "Escape" => self.close_context_menu(),
            "ArrowDown" | "ArrowUp" => {
                self.set_menu_hover(menu_step(&items, hovered, down));
                self.update_open_with(OpenWith::close);
            }
            "ArrowRight" if on_open_with => {
                self.update_open_with(|open_with| open_with.open(true));
            }
            _ if enter => return self.run_menu_item(hovered?, true),
            _ => {}
        }
        None
    }

    /// Forgets the desktop's gestures when someone else takes over.
    pub(super) fn reset_desktop_input(&mut self) {
        self.close_context_menu();
        self.cancel_rename();
        self.desktop.last_click = None;
    }

    // ---- Layout and damage -------------------------------------------------

    /// How many tiles a column of the grid holds, at least one.
    fn desktop_rows(&self) -> i32 {
        let room = self.work_area().height() - 2 * DESKTOP_MARGIN + DESKTOP_GAP;
        (room / (DESKTOP_TILE_HEIGHT + DESKTOP_GAP)).max(1)
    }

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
    }

    /// Redraws every visible icon: the visible grid's bounds.
    fn damage_desktop(&mut self) {
        let count = self.desktop_items().len();
        let rows = usize::try_from(self.desktop_rows()).unwrap_or(1);
        let first = self.desktop.scroll_column.saturating_mul(rows);
        if first >= count {
            return;
        }
        let visible = self.desktop_columns();
        let bottom = first.saturating_add(rows).min(count).saturating_sub(1);
        let last = self
            .desktop
            .scroll_column
            .saturating_add(visible)
            .saturating_mul(rows)
            .min(count)
            .saturating_sub(1);
        let corners = [first, bottom, last];
        let bounds = corners
            .into_iter()
            .filter_map(|index| self.desktop_tile(index))
            .reduce(Rect::union);
        if let Some(bounds) = bounds {
            self.damage.add(bounds);
        }
    }
}

#[cfg(test)]
mod tests;
