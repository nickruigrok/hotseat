//! Where the desktop's icons sit and how they move: each in a cell of the
//! grid, `(column, row)`, its slot when that is free and on screen, or
//! else the first free cell, down then across; scrolled by columns when
//! there are more than fit; arranged by `Sort by` and `Clean up`, gliding
//! into their new cells; and the drags from the desktop and the Start menu
//! that select, move, file, trash or drop icons, or pin an app to the
//! taskbar.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

use super::{
    DESKTOP_GAP, DESKTOP_ICON, DESKTOP_ICON_TOP, DESKTOP_MARGIN, DESKTOP_TILE_HEIGHT,
    DESKTOP_TILE_WIDTH,
};
use crate::apps::AppEntry;
use crate::damage::Rect;
use crate::files_app::natural;
use crate::shell::desktop::{DesktopItem, DesktopKind, DesktopLayout, MAX_DESKTOP_ENTRIES};
use crate::shell::wm::{
    DRAG_THRESHOLD, Drag, GRABBING_CURSOR, Hit, Part, ShellAction, Task, WindowManager,
};
use crate::ui::icons::AppIcon;
use crate::ui::motion::{NORMAL, RectTween};

/// A place on the desktop's grid: its column, then its row.
pub type Cell = (usize, usize);

/// The cursors while something is dragged: onto what takes it, and over
/// what doesn't.
const COPY_CURSOR: &str = "copy";
const NO_DROP_CURSOR: &str = "no-drop";

/// How far past its icon a drag's ghost draws: its count's badge.
pub const GHOST_EXTENT: i32 = 12;

/// The orders the desktop's icons sort in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    /// A to Z.
    Name,
    /// The newest first.
    Modified,
    /// By extension, then name.
    Type,
    /// The largest first.
    Size,
}

impl SortKey {
    /// Every order, as `Sort by` lists them.
    pub const ALL: [Self; 4] = [Self::Name, Self::Modified, Self::Type, Self::Size];

    /// What its item says.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Modified => "Modified",
            Self::Type => "Type",
            Self::Size => "Size",
        }
    }

    /// How `a` and `b` compare: the Trash first, then folders, shortcuts
    /// and files, each in this order, ties by name.
    fn compare(self, a: &DesktopItem, b: &DesktopItem) -> Ordering {
        let rank = |item: &DesktopItem| match item.kind {
            DesktopKind::Trash { .. } => 0,
            DesktopKind::Folder => 1,
            DesktopKind::Shortcut(_) => 2,
            DesktopKind::File(_) => 3,
        };
        let extension = |item: &DesktopItem| {
            item.name
                .rsplit_once('.')
                .filter(|(stem, _)| !stem.is_empty())
                .map(|(_, extension)| extension.to_lowercase())
        };
        let by = match self {
            Self::Name => Ordering::Equal,
            Self::Modified => b.modified.cmp(&a.modified),
            Self::Type => extension(a).cmp(&extension(b)),
            Self::Size => b.size.cmp(&a.size),
        };
        rank(a)
            .cmp(&rank(b))
            .then(by)
            .then_with(|| natural(a.label(), b.label()))
            .then_with(|| a.name.cmp(&b.name))
    }
}

/// What shows where a drag over the desktop would drop: the free cell the
/// icons would land in, or a ring around the folder or the Trash they
/// would go into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropMark {
    Slot(Rect),
    Ring(Rect),
}

impl DropMark {
    const fn rect(self) -> Rect {
        match self {
            Self::Slot(rect) | Self::Ring(rect) => rect,
        }
    }
}

/// What a drag carries under the pointer: its icon, where it draws, and
/// how many items it stands for.
#[derive(Debug, Clone, PartialEq)]
pub struct DragGhost {
    pub icon: AppIcon,
    pub rect: Rect,
    pub count: usize,
}

/// Where dragged icons would go if dropped now.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ItemsDrop {
    Cell(Cell),
    Folder(String),
    Trash,
    Window,
}

/// The `at`th cell, down then across, of a grid `rows` tall.
const fn nth_cell(at: usize, rows: usize) -> Cell {
    (at / rows, at % rows)
}

/// Where `cell` comes, down then across, in a grid `rows` tall: a row
/// past the last counts as the last.
fn cell_index(cell: Cell, rows: usize) -> usize {
    cell.0.saturating_mul(rows) + cell.1.min(rows - 1)
}

/// The rectangle from `a` to `b`.
fn spanned(a: (i32, i32), b: (i32, i32)) -> Rect {
    Rect::new_clamped(
        a.0.min(b.0),
        a.1.min(b.1),
        (a.0 - b.0).abs(),
        (a.1 - b.1).abs(),
    )
}

/// Whether the pointer at `at` travelled past [`DRAG_THRESHOLD`] from
/// `start`.
const fn past_threshold(start: (i32, i32), at: (i32, i32)) -> bool {
    (at.0 - start.0).abs() > DRAG_THRESHOLD || (at.1 - start.1).abs() > DRAG_THRESHOLD
}

impl WindowManager {
    // ---- The grid ----------------------------------------------------------

    /// How many tiles a column of the grid holds, at least one.
    fn desktop_rows(&self) -> usize {
        let room = self.work_area().height() - 2 * DESKTOP_MARGIN + DESKTOP_GAP;
        usize::try_from(room / (DESKTOP_TILE_HEIGHT + DESKTOP_GAP))
            .unwrap_or(0)
            .max(1)
    }

    /// How many icon columns fit inside the work area at once.
    fn desktop_columns(&self) -> usize {
        let room = self.work_area().width() - 2 * DESKTOP_MARGIN + DESKTOP_GAP;
        usize::try_from(room / (DESKTOP_TILE_WIDTH + DESKTOP_GAP))
            .unwrap_or(0)
            .max(1)
    }

    /// Puts each icon in its cell: those whose slot is free and on screen
    /// there, the rest in the first free cells, down then across, in the
    /// folder's order. An icon that had no slot gets the cell it shows in;
    /// one whose slot is below the screen's last row keeps it for when the
    /// screen grows again.
    pub(in crate::shell::wm) fn layout_desktop(&mut self) {
        let rows = self.desktop_rows();
        let desktop = &mut self.desktop;
        let mut taken = HashSet::new();
        let mut placed: Vec<Option<Cell>> = desktop
            .items
            .iter()
            .map(|item| {
                desktop
                    .slots
                    .get(&item.name)
                    .copied()
                    .filter(|&cell| cell.1 < rows && taken.insert(cell))
            })
            .collect();
        let mut next = 0;
        for (item, cell) in desktop.items.iter().zip(&mut placed) {
            if cell.is_some() {
                continue;
            }
            while taken.contains(&nth_cell(next, rows)) {
                next += 1;
            }
            let free = nth_cell(next, rows);
            taken.insert(free);
            *cell = Some(free);
            desktop.slots.entry(item.name.clone()).or_insert(free);
        }
        let cells: Vec<Cell> = placed.into_iter().flatten().collect();
        if cells != self.desktop.cells {
            self.damage_desktop();
            self.desktop.cells = cells;
            self.damage_desktop();
        }
        self.clamp_desktop_scroll();
    }

    /// Where the person arranged the icons, and the apps pinned to the
    /// taskbar, saved once either changed since it was last taken: the
    /// slots of the icons there are.
    pub fn take_desktop_layout(&mut self) -> Option<DesktopLayout> {
        let arranged = std::mem::take(&mut self.desktop.arranged);
        let pinned = self.take_pinned_apps();
        if !arranged && pinned.is_none() {
            return None;
        }
        let pinned_apps = pinned.unwrap_or_else(|| self.pinned_apps().to_vec());
        let desktop = &self.desktop;
        let slots = desktop
            .items
            .iter()
            .filter_map(|item| {
                let (column, row) = *desktop.slots.get(&item.name)?;
                let cell = [u16::try_from(column).ok()?, u16::try_from(row).ok()?];
                Some((item.name.clone(), cell))
            })
            .collect();
        Some(DesktopLayout { slots, pinned_apps })
    }

    /// Puts the icons back where `layout` saved them, those in the grid's
    /// first [`MAX_DESKTOP_ENTRIES`] columns and rows, and pins its apps to
    /// the taskbar.
    pub fn set_desktop_layout(&mut self, layout: DesktopLayout) {
        self.set_pinned_apps(layout.pinned_apps);
        self.desktop.slots = layout
            .slots
            .into_iter()
            .map(|(name, [column, row])| (name, (usize::from(column), usize::from(row))))
            .filter(|&(_, (column, row))| column < MAX_DESKTOP_ENTRIES && row < MAX_DESKTOP_ENTRIES)
            .collect();
        self.desktop.arranged = false;
        self.layout_desktop();
    }

    /// The icon called `from` was renamed `to`: it keeps its slot.
    pub fn rename_desktop_slot(&mut self, from: &str, to: &str) {
        if let Some(cell) = self.desktop.slots.remove(from) {
            self.desktop.slots.insert(to.to_owned(), cell);
            self.desktop.arranged = true;
            self.layout_desktop();
        }
    }

    /// Puts the icon called `name`, just made, in the first free cell from
    /// `cell`, down then across.
    pub fn place_desktop_item(&mut self, name: &str, cell: Cell) {
        self.arrange_into(&[name.to_owned()], cell);
        self.layout_desktop();
    }

    /// Puts the icons `names`, just dropped at screen point `at`, in the
    /// first free cells from the cell there, down then across.
    pub fn place_dropped_items(&mut self, names: &[String], (x, y): (i32, i32)) {
        let cell = self.desktop_cell_at(x, y);
        self.arrange_into(names, cell);
        self.layout_desktop();
    }

    /// Gives `names` the first free cells from `target` on, in order, the
    /// cells they show in counted free, leaving unmoved icons' saved slots
    /// intact across temporary viewport reflows.
    fn arrange_into(&mut self, names: &[String], target: Cell) {
        let rows = self.desktop_rows();
        let desktop = &mut self.desktop;
        let mut taken: HashSet<Cell> = desktop
            .items
            .iter()
            .zip(&desktop.cells)
            .filter(|(item, _)| !names.contains(&item.name))
            .map(|(_, &cell)| cell)
            .collect();
        let mut at = cell_index(target, rows);
        for name in names {
            while taken.contains(&nth_cell(at, rows)) {
                at += 1;
            }
            let cell = nth_cell(at, rows);
            taken.insert(cell);
            desktop.slots.insert(name.clone(), cell);
        }
        desktop.arranged = true;
    }

    /// The first cell from `target` on, down then across, that no icon
    /// shows in: where an icon made by dropping there lands
    /// ([`WindowManager::place_desktop_item`]).
    fn first_free_cell(&self, target: Cell) -> Cell {
        let rows = self.desktop_rows();
        let taken: HashSet<Cell> = self.desktop.cells.iter().copied().collect();
        let mut at = cell_index(target, rows);
        while taken.contains(&nth_cell(at, rows)) {
            at += 1;
        }
        nth_cell(at, rows)
    }

    /// Packs the icons into the first cells, down then across, in `order`
    /// of their indices, each gliding from where it shows.
    fn arrange_desktop(&mut self, order: &[usize]) {
        let rows = self.desktop_rows();
        let from = self.desktop_drawn_tiles();
        self.desktop.slots = order
            .iter()
            .enumerate()
            .filter_map(|(at, &index)| {
                let item = self.desktop.items.get(index)?;
                Some((item.name.clone(), nth_cell(at, rows)))
            })
            .collect();
        self.desktop.arranged = true;
        self.layout_desktop();
        self.glide_desktop_items(from);
    }

    /// Sorts the icons by `key` into the first cells.
    pub(super) fn sort_desktop(&mut self, key: SortKey) {
        let items = &self.desktop.items;
        let mut order: Vec<usize> = (0..items.len()).collect();
        order.sort_by(|&a, &b| key.compare(&items[a], &items[b]));
        self.arrange_desktop(&order);
    }

    /// Packs the icons into the first cells in their order on the grid.
    pub(super) fn clean_up_desktop(&mut self) {
        let order = self.desktop_grid_order();
        self.arrange_desktop(&order);
    }

    /// The icons' indices in their order on the grid, down then across.
    pub(super) fn desktop_grid_order(&self) -> Vec<usize> {
        let count = self.desktop_items().len();
        let mut order: Vec<usize> = (0..count).collect();
        order.sort_by_key(|&index| self.desktop.cells.get(index).copied());
        order
    }

    /// The icon next to the `index`th in the arrow `code`'s direction: the
    /// nearest one past it that way, the closest to its line first.
    pub(super) fn desktop_neighbor(&self, index: usize, code: &str) -> Option<usize> {
        let &(column, row) = self.desktop.cells.get(index)?;
        let distance = |&(other_column, other_row): &Cell| {
            let across = other_column.abs_diff(column);
            let down = other_row.abs_diff(row);
            let ahead = match code {
                "ArrowUp" => other_row < row,
                "ArrowDown" => other_row > row,
                "ArrowLeft" => other_column < column,
                "ArrowRight" => other_column > column,
                _ => false,
            };
            let vertical = matches!(code, "ArrowUp" | "ArrowDown");
            ahead.then_some(if vertical {
                (down, across)
            } else {
                (across, down)
            })
        };
        (0..self.desktop_items().len())
            .filter_map(|other| Some((distance(self.desktop.cells.get(other)?)?, other)))
            .min()
            .map(|(_, other)| other)
    }

    /// `cell`'s place on screen, shifted by the scroll column; `None` when
    /// it sits in a column off screen.
    fn desktop_cell_rect(&self, (column, row): Cell) -> Option<Rect> {
        let scroll = self.desktop.scroll_column;
        if column < scroll || column >= scroll + self.desktop_columns() {
            return None;
        }
        let shown = i32::try_from(column - scroll).ok()?;
        let row = i32::try_from(row).ok()?;
        let work = self.work_area();
        Some(Rect::new_clamped(
            work.x() + DESKTOP_MARGIN + shown * (DESKTOP_TILE_WIDTH + DESKTOP_GAP),
            work.y() + DESKTOP_MARGIN + row * (DESKTOP_TILE_HEIGHT + DESKTOP_GAP),
            DESKTOP_TILE_WIDTH,
            DESKTOP_TILE_HEIGHT,
        ))
    }

    /// The cell under `x`, `y`, on screen.
    fn desktop_cell_at(&self, x: i32, y: i32) -> Cell {
        let work = self.work_area();
        let step = |from: i32, size: i32| {
            usize::try_from((from - DESKTOP_MARGIN).max(0) / (size + DESKTOP_GAP)).unwrap_or(0)
        };
        let column = step(x - work.x(), DESKTOP_TILE_WIDTH).min(self.desktop_columns() - 1);
        let row = step(y - work.y(), DESKTOP_TILE_HEIGHT).min(self.desktop_rows() - 1);
        (self.desktop.scroll_column + column, row)
    }

    /// The `index`th icon's tile, in its cell; `None` when that sits in a
    /// column off screen.
    #[must_use]
    pub fn desktop_tile(&self, index: usize) -> Option<Rect> {
        self.desktop_items().get(index)?;
        self.desktop_cell_rect(*self.desktop.cells.get(index)?)
    }

    /// Where the `index`th icon draws now: on its way into its tile while
    /// it glides there.
    #[must_use]
    pub fn desktop_drawn_tile(&self, index: usize) -> Option<Rect> {
        let name = &self.desktop_items().get(index)?.name;
        match self
            .desktop
            .glides
            .iter()
            .find(|(glided, _)| glided == name)
        {
            Some((_, glide)) => Some(glide.current(self.now)),
            None => self.desktop_tile(index),
        }
    }

    /// Where each icon on screen draws now, by name.
    fn desktop_drawn_tiles(&self) -> Vec<(String, Rect)> {
        (0..self.desktop_items().len())
            .filter_map(|index| {
                let drawn = self.desktop_drawn_tile(index)?;
                Some((self.desktop.items[index].name.clone(), drawn))
            })
            .collect()
    }

    /// Sets each icon in `from` gliding from there into its tile, from the
    /// next tick. Under reduced motion, it jumps directly and damages both
    /// rects once.
    fn glide_desktop_items(&mut self, from: Vec<(String, Rect)>) {
        if self.style.reduced_motion {
            for (name, from) in from {
                if let Some(tile) = self
                    .desktop_index(&name)
                    .and_then(|index| self.desktop_tile(index))
                    && tile != from
                {
                    self.damage.add(from);
                    self.damage.add(tile);
                }
            }
            return;
        }
        for (name, from) in from {
            let moved = self
                .desktop_index(&name)
                .and_then(|index| self.desktop_tile(index))
                .is_some_and(|tile| tile != from);
            if moved {
                self.desktop.glides.retain(|(glided, _)| *glided != name);
                self.desktop.glides.push((name, RectTween::settled(from)));
                self.damage.add(from);
            }
        }
        self.animating |= !self.desktop.glides.is_empty();
    }

    /// Moves the icons' glides on to `now` from the tick `before`,
    /// redrawing where each was and is; whether one still runs.
    pub(super) fn tick_desktop_glides(&mut self, now: Instant, before: Instant) -> bool {
        let tiles: HashMap<String, Option<Rect>> = self
            .desktop
            .glides
            .iter()
            .map(|(name, _)| {
                let tile = self
                    .desktop_index(name)
                    .and_then(|index| self.desktop_tile(index));
                (name.clone(), tile)
            })
            .collect();
        let mut damage = Vec::new();
        if self.style.reduced_motion {
            for (name, glide) in self.desktop.glides.drain(..) {
                damage.push(glide.current(before));
                if let Some(&Some(tile)) = tiles.get(&name) {
                    damage.push(tile);
                }
            }
            for rect in damage {
                self.damage.add(rect);
            }
            return false;
        }
        self.desktop.glides.retain_mut(|(name, glide)| {
            damage.push(glide.current(before));
            let Some(&Some(tile)) = tiles.get(name) else {
                return false;
            };
            if glide.target() != tile {
                glide.retarget(tile, now, NORMAL);
            }
            damage.push(glide.current(now));
            glide.is_active(now)
        });
        for rect in damage {
            self.damage.add(rect);
        }
        !self.desktop.glides.is_empty()
    }

    // ---- Scrolling ---------------------------------------------------------

    fn max_desktop_scroll(&self) -> usize {
        let columns = self
            .desktop
            .cells
            .iter()
            .map(|&(column, _)| column + 1)
            .max()
            .unwrap_or(0);
        columns.saturating_sub(self.desktop_columns())
    }

    /// Scrolls the grid to `column`, redrawing the icons.
    fn scroll_desktop_to(&mut self, column: usize) {
        if column == self.desktop.scroll_column {
            return;
        }
        self.damage_desktop();
        self.desktop.scroll_column = column;
        self.damage_desktop();
        let (x, y) = self.pointer;
        if self.drag.is_none() {
            let hit = self.hit_test(x, y);
            self.update_hover(hit);
        }
    }

    /// Keeps the scroll within the grid's columns, and the name edited on
    /// screen: off it, it is committed.
    fn clamp_desktop_scroll(&mut self) {
        self.scroll_desktop_to(self.desktop.scroll_column.min(self.max_desktop_scroll()));
        let renamed = self
            .desktop
            .rename
            .as_ref()
            .map(|rename| rename.name.clone());
        if let Some(index) = renamed.and_then(|name| self.desktop_index(&name)) {
            self.reveal_desktop_item(index);
            if self.desktop_rename().is_none() {
                let action = self.commit_rename();
                self.defer_action(action);
            }
        }
    }

    /// Scrolls the `index`th icon's column into view.
    pub(super) fn reveal_desktop_item(&mut self, index: usize) {
        let Some(&(column, _)) = self.desktop.cells.get(index) else {
            return;
        };
        let visible = self.desktop_columns();
        let scroll = self.desktop.scroll_column;
        let next = if column < scroll {
            column
        } else if column >= scroll + visible {
            column + 1 - visible
        } else {
            return;
        };
        self.scroll_desktop_to(next.min(self.max_desktop_scroll()));
    }

    /// Scrolls the desktop grid one column forward or backward when there
    /// are more columns than fit on screen.
    pub(in crate::shell::wm) fn scroll_desktop(&mut self, forward: bool) {
        self.close_context_menu();
        if self.desktop.rename.is_some() {
            let action = self.commit_rename();
            self.defer_action(action);
        }
        let scroll = self.desktop.scroll_column;
        let next = if forward {
            (scroll + 1).min(self.max_desktop_scroll())
        } else {
            scroll.saturating_sub(1)
        };
        self.scroll_desktop_to(next);
    }

    // ---- Drags -------------------------------------------------------------

    /// A press on the desktop around the icons: a drag from there draws a
    /// marquee, which selects the icons it touches, added to the selection
    /// there was when `additive`.
    pub(super) fn start_marquee(&mut self, at: (i32, i32), additive: bool) {
        if !additive {
            self.select_desktop(None);
        }
        self.drag = Some(Drag::Marquee {
            start: at,
            current: None,
            base: self.desktop.selected.clone(),
        });
    }

    /// A press on the selected `index`th icon: a drag from there moves the
    /// selection; released where it was pressed, with `collapse`, it
    /// selects only that icon.
    pub(super) fn start_item_drag(&mut self, at: (i32, i32), index: usize, collapse: bool) {
        let (Some(tile), Some(item)) = (
            self.desktop_drawn_tile(index),
            self.desktop.items.get(index),
        ) else {
            return;
        };
        self.drag = Some(Drag::DesktopItems {
            start: at,
            grab: (at.0 - tile.x(), at.1 - tile.y()),
            moved: false,
            pressed: item.name.clone(),
            collapse,
        });
    }

    /// The pointer moved to `x`, `y` during a drag on the desktop or of a
    /// Start menu app: the marquee follows it, as do the icons or the app
    /// carried, marking where they would drop.
    pub(in crate::shell::wm) fn drag_desktop(&mut self, x: i32, y: i32, old_ghost: Option<Rect>) {
        let marquee = self.desktop_marquee();
        match &mut self.drag {
            Some(Drag::Marquee { start, current, .. }) => {
                if current.is_some() || past_threshold(*start, (x, y)) {
                    *current = Some((x, y));
                }
                self.select_by_marquee();
            }
            Some(Drag::DesktopItems { start, moved, .. }) => {
                if !*moved && past_threshold(*start, (x, y)) {
                    *moved = true;
                    // The icons carried fade where they were at once.
                    self.damage_desktop_selection();
                }
            }
            Some(Drag::Tile { index, start }) => {
                let index = *index;
                if !past_threshold(*start, (x, y)) || !self.desktop_active() {
                    return;
                }
                let Some(app) = self.launcher_match(index).cloned() else {
                    return;
                };
                self.close_launcher_menu();
                self.drag = Some(Drag::LauncherApp { app });
            }
            Some(Drag::LauncherApp { .. } | Drag::PinnedApp { dragging: true, .. }) => {}
            Some(Drag::PinnedApp {
                start, dragging, ..
            }) => {
                if !past_threshold(*start, (x, y)) {
                    return;
                }
                *dragging = true;
                // Its icon fades where it was.
                self.damage_taskbar();
            }
            _ => return,
        }
        let (drop, cursor) = self.desktop_drop_at(x, y);
        self.set_drop_mark(drop);
        let pin = self.pin_drop_at(x, y);
        self.set_pin_drop(pin);
        if let Some(cursor) = cursor {
            self.cursor = cursor;
        }
        for area in [old_ghost, self.drag_ghost().map(|ghost| ghost.rect)]
            .into_iter()
            .flatten()
        {
            self.damage.add(area.outset(GHOST_EXTENT));
        }
        for area in [marquee, self.desktop_marquee()].into_iter().flatten() {
            self.damage.add(area.outset(1));
        }
    }

    /// A drag on the desktop or of a Start menu app ended at `x`, `y` at
    /// `now`: the icons land in the cell there, or go into the folder, the
    /// Trash or the window there; the app gets a shortcut in the cell
    /// there, or is pinned to the taskbar there. A press on a selected
    /// icon released where it was selects only it.
    pub(in crate::shell::wm) fn drop_desktop(
        &mut self,
        x: i32,
        y: i32,
        now: Instant,
    ) -> Option<ShellAction> {
        let pin = self.pin_drop_at(x, y);
        let pinnable = self.pinnable_app().cloned();
        let names = self.dragged_names();
        let target = self.items_drop_at(x, y);
        let filed: Vec<String> = names
            .iter()
            .filter(|name| {
                self.desktop_index(name)
                    .is_some_and(|index| !self.desktop.items[index].is_trash())
            })
            .cloned()
            .collect();
        let cell = self
            .desktop_area_at(x, y)
            .then(|| self.desktop_cell_at(x, y));
        self.end_desktop_drag();
        match self.drag.take()? {
            Drag::DesktopItems {
                moved: false,
                pressed,
                collapse: true,
                ..
            } => {
                self.select_desktop(Some(pressed));
                None
            }
            // A shortcut carried onto the taskbar pins its app there, and
            // stays where it is.
            Drag::DesktopItems { moved: true, .. } if pin.is_some() && pinnable.is_some() => {
                if let (Some((at, _)), Some(app)) = (pin, pinnable) {
                    self.pin_app(&app, at, now);
                }
                None
            }
            Drag::DesktopItems {
                moved: true, grab, ..
            } => match target? {
                ItemsDrop::Cell(cell) => {
                    let from = Rect::new_clamped(
                        x - grab.0,
                        y - grab.1,
                        DESKTOP_TILE_WIDTH,
                        DESKTOP_TILE_HEIGHT,
                    );
                    self.arrange_into(&names, cell);
                    self.layout_desktop();
                    self.glide_desktop_items(names.into_iter().map(|name| (name, from)).collect());
                    None
                }
                // With nothing left to file, such as icons gone mid-drag,
                // nothing is asked of the compositor.
                _ if filed.is_empty() => None,
                ItemsDrop::Folder(folder) => Some(ShellAction::DesktopMoveInto {
                    names: filed,
                    folder,
                }),
                ItemsDrop::Trash => Some(ShellAction::DesktopTrash(filed)),
                ItemsDrop::Window => Some(ShellAction::DesktopDropOnWindow { x, y, names: filed }),
            },
            Drag::LauncherApp { app } => match pin {
                Some((at, _)) => {
                    self.pin_app(&app, at, now);
                    None
                }
                None => cell.map(|cell| ShellAction::AddToDesktop {
                    app,
                    at: Some(cell),
                }),
            },
            Drag::PinnedApp {
                index,
                dragging: false,
                ..
            } => self.click_task(Task::Pinned(index)),
            Drag::PinnedApp { app, .. } => {
                if let Some((at, _)) = pin {
                    self.pin_app(&app, at, now);
                }
                None
            }
            _ => None,
        }
    }

    /// Redraws what a drag on the desktop or the taskbar draws, which is
    /// going: its ghost, its marquee, its drop marks and the icons it
    /// faded.
    pub(in crate::shell::wm) fn end_desktop_drag(&mut self) {
        self.set_pin_drop(None);
        // A pinned icon carried shows where it was again.
        if matches!(self.drag, Some(Drag::PinnedApp { dragging: true, .. })) {
            self.damage_taskbar();
        }
        if let Some(ghost) = self.drag_ghost() {
            self.damage.add(ghost.rect.outset(GHOST_EXTENT));
            self.damage_desktop_selection();
        }
        if let Some(marquee) = self.desktop_marquee() {
            self.damage.add(marquee.outset(1));
        }
        self.set_drop_mark(None);
    }

    /// Selects the icons the marquee touches, and those selected before
    /// it when it adds to them.
    fn select_by_marquee(&mut self) {
        let Some(marquee) = self.desktop_marquee() else {
            return;
        };
        let Some(Drag::Marquee { base, .. }) = &self.drag else {
            return;
        };
        let mut selected = base.clone();
        for index in 0..self.desktop_items().len() {
            if self
                .desktop_tile(index)
                .is_some_and(|tile| tile.intersect(marquee).is_some())
            {
                selected.insert(self.desktop.items[index].name.clone());
            }
        }
        self.set_desktop_selection(selected);
        if self
            .desktop
            .anchor
            .as_ref()
            .is_none_or(|name| !self.desktop.selected.contains(name))
        {
            self.desktop.anchor = self
                .desktop_selection()
                .into_iter()
                .next()
                .map(str::to_owned);
        }
    }

    /// Whether `x`, `y` is on the desktop, around or on its icons.
    fn desktop_area_at(&self, x: i32, y: i32) -> bool {
        matches!(self.hit_test(x, y), Hit::Desktop | Hit::DesktopIcon(_))
    }

    /// The icons dragged: the selection in its order on the grid, the one
    /// pressed first.
    fn dragged_names(&self) -> Vec<String> {
        let Some(Drag::DesktopItems { pressed, .. }) = &self.drag else {
            return Vec::new();
        };
        let mut names = vec![pressed.clone()];
        names.extend(
            self.desktop_selection()
                .into_iter()
                .filter(|name| name != pressed)
                .map(str::to_owned),
        );
        names
    }

    /// Where the icons dragged would go if dropped at `x`, `y`: a cell of
    /// the desktop's, a folder or the Trash not among them, or a window's
    /// app; the Trash itself only moves among the cells.
    fn items_drop_at(&self, x: i32, y: i32) -> Option<ItemsDrop> {
        let names = self.dragged_names();
        let only_trash = names.iter().all(|name| {
            self.desktop_index(name)
                .is_some_and(|index| self.desktop.items[index].is_trash())
        });
        let cell = || ItemsDrop::Cell(self.desktop_cell_at(x, y));
        let drop = match self.hit_test(x, y) {
            Hit::Desktop => cell(),
            Hit::DesktopIcon(index) => {
                let item = self.desktop.items.get(index)?;
                if names.contains(&item.name) {
                    cell()
                } else if item.is_trash() {
                    ItemsDrop::Trash
                } else if item.is_folder() {
                    ItemsDrop::Folder(item.name.clone())
                } else {
                    return None;
                }
            }
            Hit::Window(_, Part::Client) | Hit::Overlay(_) => ItemsDrop::Window,
            _ => return None,
        };
        (!only_trash || matches!(drop, ItemsDrop::Cell(_))).then_some(drop)
    }

    /// The drop mark and cursor of the drag at `x`, `y`.
    fn desktop_drop_at(&self, x: i32, y: i32) -> (Option<DropMark>, Option<&'static str>) {
        match &self.drag {
            Some(Drag::DesktopItems { moved: true, .. }) => match self.items_drop_at(x, y) {
                Some(ItemsDrop::Cell(cell)) => (
                    self.desktop_cell_rect(cell).map(DropMark::Slot),
                    Some(GRABBING_CURSOR),
                ),
                Some(ItemsDrop::Folder(name)) => {
                    let ring = self
                        .desktop_index(&name)
                        .and_then(|index| self.desktop_tile(index));
                    (ring.map(DropMark::Ring), Some(GRABBING_CURSOR))
                }
                Some(ItemsDrop::Trash) => {
                    let ring = (0..self.desktop_items().len())
                        .find(|&index| self.desktop.items[index].is_trash())
                        .and_then(|index| self.desktop_tile(index));
                    (ring.map(DropMark::Ring), Some(GRABBING_CURSOR))
                }
                Some(ItemsDrop::Window) => (None, Some(COPY_CURSOR)),
                None if self.pin_drop_at(x, y).is_some() => (None, Some(COPY_CURSOR)),
                None => (None, Some(NO_DROP_CURSOR)),
            },
            Some(Drag::PinnedApp { dragging: true, .. }) => {
                if self.pin_drop_at(x, y).is_some() {
                    (None, Some(GRABBING_CURSOR))
                } else {
                    (None, Some(NO_DROP_CURSOR))
                }
            }
            Some(Drag::LauncherApp { .. }) => {
                if self.desktop_area_at(x, y) {
                    let cell = self.first_free_cell(self.desktop_cell_at(x, y));
                    let slot = self.desktop_cell_rect(cell);
                    (slot.map(DropMark::Slot), Some(COPY_CURSOR))
                } else if self.pin_drop_at(x, y).is_some() {
                    (None, Some(COPY_CURSOR))
                } else {
                    (None, Some(NO_DROP_CURSOR))
                }
            }
            _ => (None, None),
        }
    }

    fn set_drop_mark(&mut self, mark: Option<DropMark>) {
        if self.desktop.drop == mark {
            return;
        }
        for old_or_new in [self.desktop.drop, mark].into_iter().flatten() {
            self.damage.add(old_or_new.rect().outset(2));
        }
        self.desktop.drop = mark;
    }

    /// Where a drag over the desktop would drop now.
    #[must_use]
    pub const fn desktop_drop_mark(&self) -> Option<DropMark> {
        self.desktop.drop
    }

    /// The marquee being drawn, once the pointer travelled.
    #[must_use]
    pub fn desktop_marquee(&self) -> Option<Rect> {
        match &self.drag {
            Some(Drag::Marquee {
                start,
                current: Some(current),
                ..
            }) => Some(spanned(*start, *current)),
            _ => None,
        }
    }

    /// Whether the `index`th icon is being dragged, as its ghost carries
    /// it: it draws faded where it was.
    #[must_use]
    pub fn desktop_dragged(&self, index: usize) -> bool {
        matches!(self.drag, Some(Drag::DesktopItems { moved: true, .. }))
            && self.desktop_is_selected(index)
    }

    /// The Start menu app a drag would pin to the taskbar: the app carried
    /// from the Start menu, the pinned icon carried along the bar, or the
    /// installed app a lone desktop shortcut carried starts.
    pub(in crate::shell::wm) fn pinnable_app(&self) -> Option<&AppEntry> {
        match &self.drag {
            Some(
                Drag::LauncherApp { app }
                | Drag::PinnedApp {
                    app,
                    dragging: true,
                    ..
                },
            ) => Some(app),
            Some(Drag::DesktopItems { moved: true, .. }) => {
                let names = self.dragged_names();
                let [name] = names.as_slice() else {
                    return None;
                };
                let index = self.desktop_index(name)?;
                let DesktopKind::Shortcut(shortcut) = &self.desktop.items.get(index)?.kind else {
                    return None;
                };
                self.apps.iter().find(|app| {
                    app.id == shortcut.id
                        || (app.program == shortcut.program && app.args == shortcut.args)
                })
            }
            _ => None,
        }
    }

    /// What a drag carries under the pointer: the icon pressed, followed
    /// by the count of the icons dragged, or the app carried from the Start
    /// menu or along the taskbar.
    #[must_use]
    pub fn drag_ghost(&self) -> Option<DragGhost> {
        let (x, y) = self.pointer;
        match &self.drag {
            Some(Drag::DesktopItems {
                moved: true,
                grab,
                pressed,
                ..
            }) => Some(DragGhost {
                icon: self.desktop_icon(self.desktop_index(pressed)?)?,
                rect: Rect::new_clamped(
                    x - grab.0 + (DESKTOP_TILE_WIDTH - DESKTOP_ICON) / 2,
                    y - grab.1 + DESKTOP_ICON_TOP,
                    DESKTOP_ICON,
                    DESKTOP_ICON,
                ),
                count: self.dragged_names().len(),
            }),
            Some(
                Drag::LauncherApp { app }
                | Drag::PinnedApp {
                    app,
                    dragging: true,
                    ..
                },
            ) => Some(DragGhost {
                icon: AppIcon::for_app(app),
                rect: Rect::new_clamped(
                    x - DESKTOP_ICON / 2,
                    y - DESKTOP_ICON / 2,
                    DESKTOP_ICON,
                    DESKTOP_ICON,
                ),
                count: 1,
            }),
            _ => None,
        }
    }
}
