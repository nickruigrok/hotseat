//! The desktop under the windows: the icons of `Desktop` in a grid from
//! the work area's top-left corner, down then across, selected, opened,
//! renamed in place and deleted with the pointer and the keyboard; and the
//! context menus of the desktop, its icons and the Start menu's apps.

use std::collections::VecDeque;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::time::Instant;

use hotseat_proto::MouseButton;

use super::{DOUBLE_CLICK, Hit, Hover, SHADOW_EXTENT, ShellAction, WindowManager, typed_char};
use crate::apps::AppEntry;
use crate::damage::Rect;
use crate::shell::desktop::{DesktopItem, DesktopKind};
use crate::ui::text_field::TextField;
use crate::wayland::keys::{
    CONTROL, KEY_A, KEY_BACKSPACE, KEY_DELETE, KEY_END, KEY_HOME, KEY_LEFT, KEY_RIGHT, SHIFT,
};

/// An icon's tile, the room it takes in the grid.
pub const DESKTOP_TILE_WIDTH: i32 = 88;
pub const DESKTOP_TILE_HEIGHT: i32 = 94;
/// The grid's distance from the work area's edges, and between tiles.
const DESKTOP_MARGIN: i32 = 12;
const DESKTOP_GAP: i32 = 8;
/// The icon, centered near the tile's top.
pub const DESKTOP_ICON: i32 = 40;
pub const DESKTOP_ICON_TOP: i32 = 8;
/// Where the label's first line starts in the tile, and each line's
/// height.
pub const DESKTOP_LABEL_TOP: i32 = 54;
pub const DESKTOP_LINE: i32 = 16;
/// The box a name is edited in, over the label.
const RENAME_HEIGHT: i32 = 22;
const RENAME_INSET: i32 = 2;
/// A context menu: its width, its items' height and its padding.
const CONTEXT_WIDTH: i32 = 184;
pub const CONTEXT_ITEM_HEIGHT: i32 = 32;
pub const CONTEXT_PADDING: i32 = 4;

/// The desktop's own state in the window manager.
#[derive(Debug, Default)]
pub(super) struct Desktop {
    /// The folder shown, once the compositor has one.
    dir: Option<PathBuf>,
    items: Vec<DesktopItem>,
    /// The selected icon, by its file name, so it stays selected when the
    /// folder is listed again.
    selected: Option<String>,
    rename: Option<Rename>,
    menu: Option<ContextMenu>,
    /// The first column of icons currently shown on screen.
    scroll_column: usize,
    /// The last press on an icon, for a double click.
    last_click: Option<(Instant, usize)>,
    /// Whether the desktop has the keyboard rather than a window.
    pub(super) focused: bool,
    /// Renames committed by presses elsewhere, which still carry out their
    /// own actions.
    deferred: VecDeque<ShellAction>,
}

impl Desktop {
    /// Forgets the context menu, as the screen it was on changed.
    pub(super) fn menu_closed(&mut self) {
        self.menu = None;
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
    /// Edits the icon's name in place.
    Rename,
    /// Deletes what the icon is.
    Delete,
    /// Puts a shortcut to a Start menu app on the desktop.
    AddToDesktop,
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
            Self::Rename => "Rename",
            Self::Delete => "Delete",
            Self::AddToDesktop => "Add to Desktop",
        }
    }
}

/// What a context menu was opened on.
#[derive(Debug, Clone, PartialEq)]
enum MenuTarget {
    Desktop,
    Item(String),
    App(AppEntry),
}

/// An open context menu: a card of items at the pointer, kept in the work
/// area.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextMenu {
    /// The card.
    pub rect: Rect,
    /// Its items, top to bottom.
    pub commands: Vec<MenuCommand>,
    /// The item the pointer or the arrow keys are on.
    pub hovered: Option<usize>,
    target: MenuTarget,
}

impl ContextMenu {
    /// The `index`th item's row.
    #[must_use]
    pub fn item(&self, index: usize) -> Option<Rect> {
        (index < self.commands.len()).then(|| {
            let index = i32::try_from(index).unwrap_or(0);
            Rect::new_clamped(
                self.rect.x() + CONTEXT_PADDING,
                self.rect.y() + CONTEXT_PADDING + index * CONTEXT_ITEM_HEIGHT,
                self.rect.width() - 2 * CONTEXT_PADDING,
                CONTEXT_ITEM_HEIGHT,
            )
        })
    }

    fn item_at(&self, x: i32, y: i32) -> Option<usize> {
        (0..self.commands.len())
            .find(|&index| self.item(index).is_some_and(|row| row.contains(x, y)))
    }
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
        if matches!(item.kind, DesktopKind::Shortcut(_)) {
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
    }

    /// A window takes the keyboard: a rename in progress is committed.
    pub(super) fn leave_desktop(&mut self) {
        if self.desktop.focused {
            self.desktop.focused = false;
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
                let (commands, target) = match item {
                    Some(item) => {
                        let commands = if matches!(item.kind, DesktopKind::Shortcut(_)) {
                            vec![MenuCommand::Open, MenuCommand::Delete]
                        } else {
                            vec![MenuCommand::Open, MenuCommand::Rename, MenuCommand::Delete]
                        };
                        (commands, MenuTarget::Item(item.name))
                    }
                    None => (
                        vec![
                            MenuCommand::NewFolder,
                            MenuCommand::OpenInFiles,
                            MenuCommand::Refresh,
                        ],
                        MenuTarget::Desktop,
                    ),
                };
                self.open_context_menu((x, y), commands, target);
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

    /// The action opening the `index`th icon: an app starts, a folder
    /// opens in Files and a file in the browser.
    fn open_desktop_item(&self, index: usize) -> Option<ShellAction> {
        let item = self.desktop_items().get(index)?;
        let path = self.desktop.dir.as_ref()?.join(&item.name);
        Some(match &item.kind {
            DesktopKind::Shortcut(app) => ShellAction::LaunchApp((**app).clone()),
            DesktopKind::Folder => ShellAction::OpenDesktopFolder(path),
            DesktopKind::File(_) => ShellAction::OpenDesktopFile(path),
        })
    }

    /// A key while the desktop has the keyboard: the arrows move the
    /// selection through the grid, `Enter` opens it, `F2` renames it,
    /// `Delete` deletes it and `Escape` clears it; while a name is edited,
    /// keys edit it.
    pub(super) fn desktop_key(&mut self, code: &str, keysym: u32) -> Option<ShellAction> {
        if self.desktop.rename.is_some() {
            return self.rename_key(code, keysym);
        }
        let modifiers = self.modifiers;
        if modifiers.ctrl.held() || modifiers.alt.held() || modifiers.logo.held() {
            return None;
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
                Some(ShellAction::DesktopDelete(
                    self.desktop.items.get(index)?.name.clone(),
                ))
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

    /// Opens a context menu of `commands` at `x`, `y`, kept in the work
    /// area.
    fn open_context_menu(
        &mut self,
        (x, y): (i32, i32),
        commands: Vec<MenuCommand>,
        target: MenuTarget,
    ) {
        self.close_context_menu();
        let count = i32::try_from(commands.len()).unwrap_or(0);
        let work = self.work_area();
        let width = CONTEXT_WIDTH.min(work.width());
        let height = (2 * CONTEXT_PADDING + count * CONTEXT_ITEM_HEIGHT).min(work.height());
        let rect = Rect::new_clamped(
            x.min(work.right() - width).max(work.x()),
            y.min(work.bottom() - height).max(work.y()),
            width,
            height,
        );
        self.desktop.menu = Some(ContextMenu {
            rect,
            commands,
            hovered: None,
            target,
        });
        self.damage_context_menu(rect);
    }

    /// Opens the Start menu app's context menu at `x`, `y`.
    pub(super) fn open_app_menu(&mut self, (x, y): (i32, i32), app: AppEntry) {
        if self.desktop.dir.is_some() {
            self.open_context_menu(
                (x, y),
                vec![MenuCommand::AddToDesktop],
                MenuTarget::App(app),
            );
        }
    }

    pub(super) fn close_context_menu(&mut self) {
        if let Some(menu) = self.desktop.menu.take() {
            self.damage_context_menu(menu.rect);
        }
    }

    fn damage_context_menu(&mut self, rect: Rect) {
        let area = rect.outset(SHADOW_EXTENT);
        self.damage.add(area);
        if let Some(bar) = self.taskbar_bar()
            && area.intersect(bar).is_some()
        {
            self.damage.add(bar);
        }
    }

    /// A press on the open context menu: an item does what it says with
    /// the primary button, and the menu closes.
    pub(super) fn press_context_menu(
        &mut self,
        x: i32,
        y: i32,
        button: MouseButton,
    ) -> Option<ShellAction> {
        if button != MouseButton::Left {
            return None;
        }
        let index = self.desktop.menu.as_ref()?.item_at(x, y)?;
        self.run_menu_item(index)
    }

    fn run_menu_item(&mut self, index: usize) -> Option<ShellAction> {
        let menu = self.desktop.menu.clone()?;
        let command = *menu.commands.get(index)?;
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
            (MenuCommand::Delete, MenuTarget::Item(name)) => Some(ShellAction::DesktopDelete(name)),
            (MenuCommand::AddToDesktop, MenuTarget::App(app)) => {
                Some(ShellAction::AddToDesktop(app))
            }
            _ => None,
        }
    }

    /// Lights the context menu's item under the pointer.
    pub(super) fn hover_context_menu(&mut self, x: i32, y: i32) {
        let Some(menu) = &self.desktop.menu else {
            return;
        };
        let hovered = menu.item_at(x, y);
        self.set_menu_hover(hovered);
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
            .filter_map(|index| menu.item(index))
            .collect();
        for row in rows {
            self.damage.add(row);
        }
    }

    /// A key while a context menu is open: the arrows move through its
    /// items, `Enter` picks one and `Escape` closes it.
    pub(super) fn context_menu_key(&mut self, code: &str) -> Option<ShellAction> {
        let menu = self.desktop.menu.as_ref()?;
        let last = menu.commands.len().checked_sub(1)?;
        match code {
            "Escape" => self.close_context_menu(),
            "ArrowDown" => {
                let next = menu.hovered.map_or(0, |index| (index + 1).min(last));
                self.set_menu_hover(Some(next));
            }
            "ArrowUp" => {
                let next = menu.hovered.map_or(last, |index| index.saturating_sub(1));
                self.set_menu_hover(Some(next));
            }
            "Enter" | "NumpadEnter" => {
                let index = menu.hovered?;
                return self.run_menu_item(index);
            }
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

    /// The `index`th icon's name box.
    fn rename_rect(&self, index: usize) -> Option<Rect> {
        let tile = self.desktop_tile(index)?;
        Some(Rect::new_clamped(
            tile.x() + RENAME_INSET,
            tile.y() + DESKTOP_LABEL_TOP - 3,
            tile.width() - 2 * RENAME_INSET,
            RENAME_HEIGHT,
        ))
    }

    fn damage_desktop_item(&mut self, index: usize) {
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
