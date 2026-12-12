//! A folder's table as Files draws it: a pinned header of sortable
//! columns over scrolling rows, each an item's icon, name, when it
//! changed, its type and its size, folders opening in place under a
//! disclosure chevron. Files draws its list with it, and Quick Look a
//! folder's, so both look and behave alike.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io;
use std::ops::Range;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use rustix::fs::{CWD, Mode, OFlags, openat};
use tiny_skia::{Color, ColorU8, Pixmap};

use super::{Column, Entry, UNKNOWN_SIZE, list_fd, modified_label, size_label};
use crate::damage::Rect;
use crate::files::open_dir;
use crate::shell::{Palette, to_f32};
use crate::time_zone::TimeZone;
use crate::ui::draw::{self, BODY, CAPTION, CAPTION_STRONG, LabelCache, with_alpha};
use crate::ui::icons::{Direction, Glyph};
use crate::ui::thumbnails::{self, Thumb, Thumbnails};
use crate::ui::tokens::{CONTROL_RADIUS, DOUBLE_CLICK, DOUBLE_CLICK_SLOP};
use crate::ui::widgets::Ui;
use crate::wayland::keys::{KEY_DOWN, KEY_END, KEY_HOME, KEY_PAGEDOWN, KEY_UP};

/// The column header's height, its hairline on the last row.
pub(crate) const HEADER_HEIGHT: i32 = 32;
/// The rows' inset from the list's sides, their text's padding inside
/// them, and the list's padding above the first and below the last.
pub(crate) const LIST_INSET: i32 = 8;
const CELL_PADDING: i32 = 12;
pub(crate) const LIST_PADDING: i32 = 4;
/// A row, its icon and the gap after it.
pub(crate) const ROW: i32 = 36;
pub(crate) const ICON: i32 = 16;
pub(crate) const ICON_GAP: i32 = 8;
/// The column a folder's disclosure chevron takes before every row's icon
/// in a folder's list, and how far each folder opened in place indents
/// what it holds.
const DISCLOSURE: i32 = 16;
const INDENT: i32 = 18;
/// The room a name keeps after its icon however deep its row is.
const NAME_ROOM: i32 = 64;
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
/// A selected row's accent tint.
const SELECTED_ALPHA: u8 = 34;

/// Where a table's parts are in a window, and how it draws its rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Table {
    /// The column header's top.
    header: i32,
    /// The scrolling list under it.
    list: Rect,
    /// The rows' text: from its left, and its width.
    content: (i32, i32),
    /// The columns shown, each with its left and width, Name first.
    columns: Vec<(Column, i32, i32)>,
}

/// How one row is drawn.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RowLook<A> {
    /// Its place among the rows shown, and how far they are scrolled.
    pub position: usize,
    pub scroll: i32,
    /// What a click on it does.
    pub action: A,
    /// Its disclosure chevron: whether it is open, and what a click on it
    /// does; none for a row that doesn't open in place.
    pub disclose: Option<(bool, A)>,
    /// How it is selected, when it is.
    pub selected: Option<Selected>,
    /// Whether it is cut, drawn faded.
    pub cut: bool,
    /// Whether it wears the keyboard's ring.
    pub ring: bool,
    /// Whether its name is drawn: not while a field renames it.
    pub named: bool,
}

/// How a selected row is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Selected {
    /// Whether the rows above and below are selected too: a band of
    /// selected rows is drawn as one.
    pub above: bool,
    pub below: bool,
    /// Whether the selection is the window's focus, drawn in the accent.
    pub active: bool,
}

/// Where a table's part is drawn: its rectangle in the window, the
/// pointer, which lights what it is over, and the click targets drawn.
pub(crate) type Spot<'a, A> = (Rect, Option<(i32, i32)>, &'a mut Vec<(Rect, A)>);

impl Table {
    /// A table filling `area` of a window: its header at the top, the list
    /// under it. Top-level icons align flush with the Name header; expandable
    /// folders place their disclosure chevron in the left margin inside the
    /// row highlight so rows never shift horizontally when folders appear or
    /// disappear.
    pub(crate) fn new(area: Rect) -> Self {
        const LEFT_INSET: i32 = LIST_INSET + DISCLOSURE;
        const RIGHT_INSET: i32 = 16;
        let content = (
            area.x() + LEFT_INSET,
            area.width() - LEFT_INSET - RIGHT_INSET,
        );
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
        let list_top = area.y() + HEADER_HEIGHT;
        Self {
            header: area.y(),
            list: Rect::new_clamped(area.x(), list_top, area.width(), area.bottom() - list_top),
            content,
            columns,
        }
    }

    /// The scrolling list, in window coordinates.
    pub(crate) const fn list(&self) -> Rect {
        self.list
    }

    /// The Name column's width.
    pub(crate) fn name_width(&self) -> i32 {
        self.columns.first().map_or(0, |&(_, _, width)| width)
    }

    /// The `index`th row's rectangle on the list's layer, scrolled by
    /// `scroll`.
    pub(crate) fn row(&self, index: usize, scroll: i32) -> Rect {
        Rect::new_clamped(
            LIST_INSET,
            LIST_PADDING.saturating_add(to_i32_from(index).saturating_mul(ROW)) - scroll,
            self.list.width() - 2 * LIST_INSET,
            ROW,
        )
    }

    /// The list's height with `rows` rows.
    pub(crate) fn content_height(rows: usize) -> i32 {
        to_i32_from(rows)
            .saturating_mul(ROW)
            .saturating_add(2 * LIST_PADDING)
    }

    /// How far a list of `rows` rows scrolls.
    pub(crate) fn max_scroll(&self, rows: usize) -> f32 {
        to_f32((Self::content_height(rows) - self.list.height()).max(0))
    }

    /// The rows of `rows` in view, scrolled by `scroll`.
    pub(crate) fn visible(&self, scroll: i32, rows: usize) -> Range<usize> {
        let first = usize::try_from((scroll - LIST_PADDING) / ROW).unwrap_or(0);
        let count = usize::try_from(self.list.height() / ROW + 2).unwrap_or(0);
        first.min(rows)..(first + count).min(rows)
    }

    /// How many rows a page key moves.
    pub(crate) fn page(&self) -> usize {
        usize::try_from(self.list.height() / ROW - 1)
            .unwrap_or(1)
            .max(1)
    }

    /// Where the list, heading for `scroll`, must scroll to show the
    /// `position`th row: none when it shows already.
    pub(crate) fn reveal(&self, position: usize, scroll: i32) -> Option<i32> {
        let row = self.row(position, 0);
        let height = self.list.height();
        if row.y() - LIST_PADDING < scroll {
            Some(row.y() - LIST_PADDING)
        } else if row.bottom() + LIST_PADDING > scroll + height {
            Some(row.bottom() + LIST_PADDING - height)
        } else {
            None
        }
    }

    /// How far right of the Name column `entry`'s icon is: 0 at the top
    /// level (flush with the Name header), and one step for each folder
    /// opened in place it is inside, bounded so the name keeps [`NAME_ROOM`].
    pub(crate) fn indent(&self, entry: &Entry) -> i32 {
        let deepest = self.name_width() - ICON - ICON_GAP - CELL_PADDING - NAME_ROOM;
        to_i32_from(entry.depth)
            .saturating_mul(INDENT)
            .min(deepest.max(0))
    }

    /// Where `entry`'s icon starts on the list's layer.
    pub(crate) fn icon_x(&self, entry: &Entry) -> i32 {
        self.content.0 - self.list.x() + self.indent(entry)
    }

    /// The column header, pinned over the list: each column's label, the
    /// one sorted by with a chevron, `(column, descending)`, each a click
    /// target for `sort` of its column.
    pub(crate) fn draw_header<A: Copy + PartialEq>(
        &self,
        ui: &mut Ui<'_, A>,
        (sorted, descending): (Column, bool),
        sort: impl Fn(Column) -> A,
    ) {
        let palette = ui.palette;
        let top = self.header;
        let center_y = top + 15;
        let last = self.columns.len() - 1;
        let content_right = self.content.0 + self.content.1;
        for (index, &(column, x, width)) in self.columns.iter().enumerate() {
            let left = if index == 0 {
                self.list.x() + LIST_INSET
            } else {
                x
            };
            let right = if index == last {
                self.list.right() - LIST_INSET
            } else {
                x + width
            };
            let hovered = ui.hit(
                Rect::new_clamped(left, top, right - left, HEADER_HEIGHT - 1),
                sort(column),
            );
            let active = sorted == column;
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
                let direction = if descending {
                    Direction::Down
                } else {
                    Direction::Up
                };
                ui.glyph(Glyph::SmallChevron(direction), (chevron_x, center_y), color);
            }
        }
        ui.divider(self.list.x(), top + HEADER_HEIGHT - 1, self.list.width());
    }

    /// Draws `entry`'s row on the list's layer as `look` has it: its
    /// selection or hover, its icon, or its picture's `thumb` once made,
    /// its name and columns, ages told as of `now`, its disclosure chevron
    /// and the keyboard's ring.
    pub(crate) fn draw_row<A: Copy + PartialEq>(
        &self,
        ui: &mut Ui<'_, A>,
        (entry, thumb): (&Entry, Option<&Thumb>),
        look: &RowLook<A>,
        now: SystemTime,
    ) {
        let palette = ui.palette;
        let rect = self.row(look.position, look.scroll);
        let hovered = ui.hit(rect, look.action);
        let fade = |color| fade(color, look.cut);
        let radius = to_f32(CONTROL_RADIUS);
        if let Some(selected) = look.selected {
            // Selected neighbours merge into one band.
            let corner = |merged: bool| if merged { 0.0 } else { radius };
            let fill = if selected.active {
                with_alpha(palette.accent, SELECTED_ALPHA)
            } else {
                palette.pressed
            };
            let transform = ui.transform();
            let (top, bottom) = (corner(selected.above), corner(selected.below));
            draw::fill_rounded(
                ui.pixmap(),
                rect,
                [top, top, bottom, bottom],
                fade(fill),
                transform,
            );
        } else if hovered {
            ui.fill(rect, radius, fade(palette.hover));
        }
        self.cells(ui, (entry, thumb), (rect.y() + ROW / 2, look), now);
        if let Some((open, action)) = look.disclose {
            let x = self.icon_x(entry) - DISCLOSURE;
            let chevron = Rect::new_clamped(x, rect.y(), DISCLOSURE, ROW);
            let lit = ui.hit(chevron, action);
            let color = if lit {
                palette.text
            } else {
                palette.text_muted
            };
            let direction = if open {
                Direction::Down
            } else {
                Direction::Right
            };
            let center = (x + DISCLOSURE / 2, rect.y() + ROW / 2);
            ui.glyph(Glyph::SmallChevron(direction), center, fade(color));
        }
        if look.ring {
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

    /// A row's icon or thumbnail, name and columns, centered on
    /// `center_y`.
    fn cells<A: Copy + PartialEq>(
        &self,
        ui: &mut Ui<'_, A>,
        (entry, thumb): (&Entry, Option<&Thumb>),
        (center_y, look): (i32, &RowLook<A>),
        now: SystemTime,
    ) {
        let palette = ui.palette;
        let fade = |color| fade(color, look.cut);
        let indent = self.indent(entry);
        let icon_x = self.icon_x(entry);
        let square = Rect::new_clamped(icon_x, center_y - ICON / 2, ICON, ICON);
        if let Some(thumb) = thumb {
            let (transform, dark) = (ui.transform(), palette.dark);
            let opacity = if look.cut { 0.5 } else { 1.0 };
            thumbnails::draw(
                ui.pixmap(),
                thumb,
                square,
                (transform, dark, opacity),
                thumbnails::ROW,
            );
        } else {
            super::draw_icon(
                ui,
                square,
                (entry.icon.as_ref(), entry.kind, entry.link),
                look.cut,
            );
        }
        if look.named {
            let room = self.name_width() - indent - ICON - ICON_GAP - CELL_PADDING;
            ui.label_centered(
                &entry.label,
                (icon_x + ICON + ICON_GAP, center_y),
                BODY,
                fade(palette.text),
                room,
            );
        }
        let muted = fade(palette.text_muted);
        for &(column, x, width) in self.columns.iter().skip(1) {
            let x = x - self.list.x();
            let room = width - CELL_PADDING;
            match column {
                Column::Modified => {
                    let time_zone = TimeZone::local();
                    let text = entry
                        .modified
                        .map(|modified| modified_label(modified, now, &time_zone))
                        .unwrap_or_default();
                    ui.label_centered(&text, (x, center_y), CAPTION.tabular(), muted, room);
                }
                Column::Type => {
                    ui.label_centered(&entry.type_label, (x, center_y), CAPTION, muted, room);
                }
                Column::Size => {
                    let text = entry
                        .size
                        .filter(|_| !entry.is_folder())
                        .map_or_else(|| UNKNOWN_SIZE.to_owned(), size_label);
                    let style = CAPTION.tabular();
                    let text_width = ui.text_width(&text, style).min(room);
                    let right = x + width;
                    ui.label_centered(&text, (right - text_width, center_y), style, muted, room);
                }
                Column::Name => {}
            }
        }
    }
}

/// The thumbnail of `entry` in `dir` from `thumbnails`, for its row at
/// `scale`, when it is a picture, once made: none for a link, which is
/// shown as what it points at.
pub(crate) fn thumb(
    thumbnails: &Thumbnails,
    dir: &Path,
    entry: &Entry,
    scale: i32,
) -> Option<Thumb> {
    if !entry.regular || entry.link {
        return None;
    }
    let side = u32::try_from(ICON * scale).ok()?;
    let stamp = (entry.modified?, entry.size?);
    thumbnails.get(&dir.join(&entry.name), stamp, side)
}

/// Draws the list of `table` on `layer`, kept between frames and made
/// anew when the list's size changes, with `draw`, then puts it on
/// `pixmap` in its place: so its rows scroll under the header, clipped.
/// Its click targets join `hits`, where `pointer` lights them.
pub(crate) fn draw_list<A: Copy + PartialEq>(
    layer: &mut Option<Pixmap>,
    (pixmap, labels, palette): (&mut Pixmap, &mut LabelCache, Palette),
    (list, pointer, hits): Spot<'_, A>,
    draw: impl FnOnce(&mut Ui<'_, A>),
) {
    let shown = list.scale(labels.scale());
    let kept = layer.take().filter(|layer| {
        (draw::pixmap_width(layer), draw::pixmap_height(layer)) == (shown.width(), shown.height())
    });
    *layer = kept.or_else(|| {
        let side = |pixels: i32| u32::try_from(pixels).unwrap_or(1);
        Pixmap::new(side(shown.width()), side(shown.height()))
    });
    let Some(layer) = layer else {
        return;
    };
    layer.fill(Color::TRANSPARENT);
    let origin = (list.x(), list.y());
    let mut ui = Ui::new(layer, labels, palette, origin, list, pointer, hits);
    draw(&mut ui);
    draw::blit(pixmap, ui.pixmap(), shown.x(), shown.y());
}

/// The sort after a click on `column`'s header: the other way when it is
/// sorted by already, else by it, newest and largest first, names and
/// types from A.
pub(crate) fn sort_by((sorted, descending): (Column, bool), column: Column) -> (Column, bool) {
    if sorted == column {
        (column, !descending)
    } else {
        (column, matches!(column, Column::Modified | Column::Size))
    }
}

/// What `dir` holds, with what each folder of `open`, by its path from
/// `dir`, holds after it, a shortcut shown as its app with its icon from
/// `icon_dirs`; and the folders of `open` still opened in place. Each
/// level is listed at most once and expanded subfolders are opened strictly
/// with `O_NOFOLLOW`, no deeper than a folder [`Entry::expandable`] opens.
pub(crate) fn list_tree(
    dir: &Path,
    open: &HashSet<OsString>,
    icon_dirs: &[PathBuf],
) -> io::Result<(Vec<Entry>, HashSet<OsString>)> {
    let fd = openat(
        CWD,
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    list_tree_fd(&fd, open, icon_dirs)
}

/// What the open directory `root` holds, with each opened subfolder walked
/// strictly relative to its parent descriptor with `O_NOFOLLOW`.
pub(crate) fn list_tree_fd(
    root: impl AsFd,
    open: &HashSet<OsString>,
    icon_dirs: &[PathBuf],
) -> io::Result<(Vec<Entry>, HashSet<OsString>)> {
    let mut entries = Vec::new();
    let mut opened = HashSet::new();
    walk_tree(
        root,
        Path::new(""),
        0,
        open,
        icon_dirs,
        &mut entries,
        &mut opened,
    )?;
    Ok((entries, opened))
}

fn walk_tree(
    dir: impl AsFd,
    prefix: &Path,
    depth: usize,
    open: &HashSet<OsString>,
    icon_dirs: &[PathBuf],
    entries: &mut Vec<Entry>,
    opened: &mut HashSet<OsString>,
) -> io::Result<()> {
    let children = list_fd(&dir, icon_dirs)?;
    let mut subdirs = Vec::new();
    for child in children {
        let leaf = child.name.clone();
        let rel = if prefix.as_os_str().is_empty() {
            PathBuf::from(&leaf)
        } else {
            prefix.join(&leaf)
        };
        let entry = Entry {
            name: rel.clone().into_os_string(),
            depth,
            ..child
        };
        if entry.expandable() && open.contains(&entry.name) {
            subdirs.push((leaf, rel));
        }
        entries.push(entry);
    }
    for (leaf, rel) in subdirs {
        let Ok(child_fd) = open_dir(&dir, leaf.as_os_str()) else {
            continue;
        };
        if walk_tree(&child_fd, &rel, depth + 1, open, icon_dirs, entries, opened).is_ok() {
            opened.insert(rel.into_os_string());
        }
    }
    Ok(())
}

/// Closes the folder `name` opened in place among `open`, with every
/// folder opened in it.
pub(crate) fn close(open: &mut HashSet<OsString>, name: &OsStr) {
    open.retain(|path| !inside(path, name));
}

/// Whether `path` is `folder` or in it, both from the folder shown.
pub(crate) fn inside(path: &OsStr, folder: &OsStr) -> bool {
    Path::new(path).starts_with(folder)
}

/// The row an arrow, Home, End or a page key moves the cursor to from
/// `current`, among `count` rows, `page` to a page; none when there are
/// none.
pub(crate) fn step(key: u32, current: Option<usize>, count: usize, page: usize) -> Option<usize> {
    let last = count.checked_sub(1)?;
    Some(match (key, current) {
        (KEY_DOWN, None) | (KEY_HOME, _) => 0,
        (KEY_UP, None) | (KEY_END, _) => last,
        (KEY_DOWN, Some(at)) => (at + 1).min(last),
        (KEY_UP, Some(at)) => at.saturating_sub(1),
        (KEY_PAGEDOWN, at) => (at.unwrap_or(0) + page).min(last),
        (_, at) => at.unwrap_or(0).saturating_sub(page),
    })
}

/// The last plain press on a row: its name, where and when.
pub(crate) type Press = (OsString, (i32, i32), Instant);

/// Whether a plain press on the row of `name` at `at`, `now`, is the
/// second of a double click after `last`.
pub(crate) fn double_click(
    last: Option<Press>,
    name: &OsStr,
    at: (i32, i32),
    now: Instant,
) -> bool {
    last.is_some_and(|(last, (x, y), when)| {
        last == name
            && now.saturating_duration_since(when) < DOUBLE_CLICK
            && (at.0 - x).abs().max((at.1 - y).abs()) <= DOUBLE_CLICK_SLOP
    })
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

/// `count`, as pixels are counted, saturating.
fn to_i32_from(count: usize) -> i32 {
    i32::try_from(count).unwrap_or(i32::MAX)
}

/// `color`, at half its alpha for an item that is cut.
pub(crate) const fn fade(color: ColorU8, cut: bool) -> ColorU8 {
    if cut {
        with_alpha(color, color.alpha() / 2)
    } else {
        color
    }
}
