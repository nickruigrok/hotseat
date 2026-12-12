//! The controls the built-in apps are made of, drawn immediate-mode: each
//! frame draws every control and records where it can be clicked, and the
//! next click is matched against those rectangles.

use std::time::{Duration, Instant};

use tiny_skia::{ColorU8, LineCap, LineJoin, PathBuilder, Pixmap, Stroke, Transform};

use super::draw::{
    self, BADGE, BODY, CAPTION, HEADING, Label, LabelCache, PAGE_TITLE, STRONG, WHITE, mix, rgb,
    with_alpha,
};
use super::icons::{self, AppIcon, Glyph};
#[cfg(unix)]
use super::text_field::TextField;
use super::tokens::{
    CARD_INSET, CARD_RADIUS, CONTROL_HEIGHT, CONTROL_RADIUS, PILL_RADIUS, ROW_HEIGHT,
    SEGMENT_INSET, SEGMENT_THUMB_RADIUS, TALL_ROW_HEIGHT,
};
use crate::damage::Rect;
use crate::shell::{Palette, TextStyle, to_f32, to_i32};

/// A toggle switch's size.
pub const TOGGLE_SIZE: (i32, i32) = (38, 22);
/// A sidebar entry's height, and the gap between entries.
pub const NAV_ITEM_HEIGHT: i32 = 32;
pub const NAV_ITEM_GAP: i32 = 2;
/// The widest a page's cards grow.
pub const MAX_CONTENT: i32 = 680;
/// A read-only row's height.
pub const INFO_ROW: i32 = 40;
/// A page title's line, and the gap under it.
const PAGE_TITLE_LINE: i32 = 28;
pub const PAGE_TITLE_GAP: i32 = 16;
/// A section heading's gap above it, its line, and the gap under it.
pub const SECTION_GAP: i32 = 20;
const SECTION_LINE: i32 = 16;
const SECTION_BELOW: i32 = 8;
/// A segment's leading glyph and the gap after it, and the padding at a
/// segment's start with a glyph and without, and at its end.
const SEGMENT_GLYPH: i32 = 14;
const SEGMENT_GLYPH_GAP: i32 = 6;
const SEGMENT_START: i32 = 10;
const SEGMENT_PADDING: i32 = 12;

/// A menu's padding around its rows, a caption's and a divider's height,
/// the inset of a row's label without a check mark and with one, the gap
/// before an item's shortcut, and the room a submenu's chevron takes
/// before the row's end.
pub const MENU_PADDING: i32 = 4;
const MENU_CAPTION: i32 = 28;
const MENU_DIVIDER: i32 = 9;
const MENU_LEAD: i32 = 10;
const MENU_CHECK_LEAD: i32 = 28;
/// An item's icon's side, and the gap after it before the label.
const MENU_ICON: i32 = 16;
const MENU_ICON_GAP: i32 = 8;
const MENU_SHORTCUT_GAP: i32 = 24;
const MENU_CHEVRON: i32 = 18;
/// How far a submenu overlaps its menu's edge, so the pointer never
/// crosses a gap on its way from the row to it.
const SUBMENU_OVERLAP: i32 = 2;
/// A menu's narrowest and widest, and its least gap to the bounds' edge.
pub const MENU_WIDTH: (i32, i32) = (180, 320);
pub const MENU_MARGIN: i32 = 8;
/// How far a menu card's soft shadow reaches past it: its outermost
/// layer's outset plus that layer's drop.
pub const MENU_SHADOW_EXTENT: i32 = 12 + 6;
/// The Properties card's width, its title's line, the gap above its Close
/// button and that button's width.
pub const PROPERTIES_WIDTH: i32 = 420;
const PROPERTIES_TITLE: i32 = 32;
const PROPERTIES_BUTTON_GAP: i32 = 12;
const PROPERTIES_BUTTON: i32 = 88;
/// How long the pointer rests on something before its tooltip shows.
pub const TOOLTIP_DWELL: Duration = Duration::from_millis(450);
/// A tooltip's height, its text's padding at either end, its gap to what
/// it describes, and its widest.
const TOOLTIP_HEIGHT: i32 = 26;
const TOOLTIP_PADDING: i32 = 10;
const TOOLTIP_GAP: i32 = 6;
pub const TOOLTIP_MAX_WIDTH: i32 = 360;
/// A toast's height, its gap to the foot of the area it shows in, and its
/// widest.
pub const TOAST_HEIGHT: i32 = 44;
const TOAST_MARGIN: i32 = 16;
pub const TOAST_MAX_WIDTH: i32 = 480;
/// How far a tooltip's or a toast's soft shadow reaches past it: its
/// outermost layer's outset plus that layer's drop.
pub const FLOAT_SHADOW_EXTENT: i32 = 4 + 2;
/// A progress bar's height, and how long its gliding pill takes to go
/// across and back when there is no fraction to show.
pub const PROGRESS_HEIGHT: i32 = 6;
const PROGRESS_CYCLE: Duration = Duration::from_millis(1400);
/// A text field's selection band and caret.
const SELECTION_HEIGHT: i32 = 18;
const CARET: (i32, i32) = (2, 16);

/// How far a field's line is scrolled left to keep its caret, `caret_x`
/// pixels from the line's start, inside a field `width` wide.
const fn line_offset(caret_x: i32, width: i32) -> i32 {
    let offset = caret_x - width + CARET.0;
    if offset > 0 { offset } else { 0 }
}

/// Where a [`Ui::progress_bar`]'s gliding pill is `elapsed` after it
/// started: easing from its left (0) to its right (1) and back.
#[must_use]
pub fn progress_phase(elapsed: Duration) -> f32 {
    let turns = elapsed.as_secs_f32() / PROGRESS_CYCLE.as_secs_f32();
    0.5 - 0.5 * (turns * std::f32::consts::TAU).cos()
}

/// A marquee selecting what it touches: the accent faintly over `rect`,
/// inside a 1 pixel line of it.
pub fn draw_marquee(pixmap: &mut Pixmap, rect: Rect, accent: ColorU8, transform: Transform) {
    draw::fill_rect(pixmap, rect, with_alpha(accent, 36), transform);
    draw::stroke_rounded(pixmap, rect, [0.0; 4], 1.0, accent, transform);
}

/// The character boundary of `field`'s text a click `x` pixels from the
/// left of its line, `width` wide and scrolled as drawn, lands nearest:
/// `cursor_x` measures the width of the text's first bytes. Found by
/// halving the boundaries.
#[cfg(unix)]
pub fn caret_at(
    field: &TextField,
    x: i32,
    width: i32,
    mut cursor_x: impl FnMut(usize) -> i32,
) -> usize {
    let x = x + line_offset(cursor_x(field.caret()), width);
    let text = field.text();
    let boundaries: Vec<usize> = text
        .char_indices()
        .map(|(index, _)| index)
        .chain([text.len()])
        .collect();
    let (mut low, mut high) = (0, boundaries.len() - 1);
    while low < high {
        let middle = usize::midpoint(low, high);
        if cursor_x(boundaries[middle]) < x {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    // `low` is the first boundary at or past `x`: the one before it may
    // be nearer.
    if low > 0 {
        let before = cursor_x(boundaries[low - 1]);
        let after = cursor_x(boundaries[low]);
        if x - before < after - x {
            return boundaries[low - 1];
        }
    }
    boundaries[low]
}

/// A popup menu's line.
#[derive(Debug, Clone, Copy)]
pub enum MenuEntry<'a, A> {
    /// Something to choose.
    Item(MenuItem<'a, A>),
    /// A muted line of text, such as a question.
    Caption(&'a str),
    /// A hairline between groups.
    Divider,
}

/// A menu's item.
#[derive(Debug, Clone, Copy)]
pub struct MenuItem<'a, A> {
    /// What it does.
    pub label: &'a str,
    /// Its key, shown muted on the right.
    pub shortcut: Option<&'a str>,
    /// Whether a check mark shows it on; `None` when it isn't a setting.
    pub checked: Option<bool>,
    /// Whether it destroys something: drawn in the close button's red.
    pub danger: bool,
    /// Whether it opens a submenu: a chevron on the right says so.
    pub submenu: bool,
    /// The icon drawn before its label, such as an app's.
    pub icon: Option<&'a AppIcon>,
    /// What clicking it does.
    pub action: A,
}

/// What kind of line a menu's line is, which sets its height.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuLineKind {
    /// Something to choose.
    Item,
    /// A muted line of text.
    Caption,
    /// A hairline between groups.
    Divider,
}

impl MenuLineKind {
    /// The line's height.
    #[must_use]
    pub const fn height(self) -> i32 {
        match self {
            Self::Item => NAV_ITEM_HEIGHT,
            Self::Caption => MENU_CAPTION,
            Self::Divider => MENU_DIVIDER,
        }
    }
}

impl<A> MenuEntry<'_, A> {
    /// The line's kind.
    #[must_use]
    pub const fn kind(&self) -> MenuLineKind {
        match self {
            Self::Item(_) => MenuLineKind::Item,
            Self::Caption(_) => MenuLineKind::Caption,
            Self::Divider => MenuLineKind::Divider,
        }
    }
}

/// Each of a menu's `entries`' heights.
#[must_use]
pub fn menu_heights<A>(entries: &[MenuEntry<'_, A>]) -> Vec<i32> {
    entries.iter().map(|entry| entry.kind().height()).collect()
}

/// The width a menu card of `entries` takes, within [`MENU_WIDTH`], its
/// texts as wide as `measure` says in their styles: the drawn width, or
/// an estimate where no text is measured.
pub fn menu_width_by<A>(
    entries: &[MenuEntry<'_, A>],
    mut measure: impl FnMut(&str, TextStyle) -> i32,
) -> i32 {
    let (_, lead) = menu_leads(entries);
    let widest = entries
        .iter()
        .map(|entry| match entry {
            MenuEntry::Item(item) => {
                let shortcut = item
                    .shortcut
                    .map_or(0, |shortcut| MENU_SHORTCUT_GAP + measure(shortcut, CAPTION));
                let chevron = if item.submenu { MENU_CHEVRON } else { 0 };
                lead + measure(item.label, BODY) + shortcut + chevron + MENU_LEAD
            }
            MenuEntry::Caption(text) => 2 * MENU_LEAD + measure(text, CAPTION),
            MenuEntry::Divider => 0,
        })
        .max()
        .unwrap_or(0);
    menu_card_width(widest)
}

/// The item after or before `current` of a menu's `items`, by their
/// lines, stopping at the ends; from the first or the last when none is.
#[must_use]
pub fn menu_step(items: &[usize], current: Option<usize>, down: bool) -> Option<usize> {
    let last = items.len().checked_sub(1)?;
    let at = current.and_then(|current| items.iter().position(|&item| item == current));
    let next = match (at, down) {
        (None, true) => 0,
        (None, false) => last,
        (Some(at), true) => (at + 1).min(last),
        (Some(at), false) => at.saturating_sub(1),
    };
    items.get(next).copied()
}

/// A menu card's width around its widest line, within [`MENU_WIDTH`].
#[must_use]
pub const fn menu_card_width(widest: i32) -> i32 {
    let width = widest + 2 * MENU_PADDING;
    if width < MENU_WIDTH.0 {
        MENU_WIDTH.0
    } else if width > MENU_WIDTH.1 {
        MENU_WIDTH.1
    } else {
        width
    }
}

/// The total height a menu holding lines `heights` tall takes, including padding.
#[must_use]
pub fn menu_content_height(heights: &[i32]) -> i32 {
    2 * MENU_PADDING + heights.iter().sum::<i32>()
}

/// A menu's card `width` wide holding lines `heights` tall, with its
/// top-left corner at `at`: flipped left or up to end at `at` when it
/// would cross `bounds` less [`MENU_MARGIN`], then kept inside them.
#[must_use]
pub fn menu_card_rect(at: (i32, i32), bounds: Rect, width: i32, heights: &[i32]) -> Rect {
    let height = menu_content_height(heights);
    Rect::new_clamped(
        place(at.0, width, (bounds.x(), bounds.right())),
        place(at.1, height, (bounds.y(), bounds.bottom())),
        width,
        height,
    )
}

/// A submenu's card `width` wide holding lines `heights` tall, opened from
/// the row `trigger` of the menu card `parent`: beside it on the right,
/// overlapping its edge a little, its first line level with `trigger`;
/// on the left instead when it would cross `bounds` less [`MENU_MARGIN`],
/// then kept inside them. When the lines are taller than `bounds` less
/// margins, the card caps its height to fit so its content scrolls.
#[must_use]
pub fn submenu_card_rect(
    parent: Rect,
    trigger: Rect,
    bounds: Rect,
    width: i32,
    heights: &[i32],
) -> Rect {
    let max_height = (bounds.height() - 2 * MENU_MARGIN).max(NAV_ITEM_HEIGHT + 2 * MENU_PADDING);
    let height = menu_content_height(heights).min(max_height);
    let right = parent.right() - SUBMENU_OVERLAP;
    let x = if right + width > bounds.right() - MENU_MARGIN {
        parent.x() - width + SUBMENU_OVERLAP
    } else {
        right
    };
    Rect::new_clamped(
        keep_inside(x, width, (bounds.x(), bounds.right())),
        keep_inside(
            trigger.y() - MENU_PADDING,
            height,
            (bounds.y(), bounds.bottom()),
        ),
        width,
        height,
    )
}

/// The width of a floating pill, a tooltip or a toast, whose text is
/// `text_width` wide: its `padding` at either end included, at most `max`.
const fn float_width(text_width: i32, padding: i32, max: i32) -> i32 {
    let width = text_width + 2 * padding;
    if width < max { width } else { max }
}

/// A tooltip `width` wide for `anchor`, what it describes: centered under
/// it, or over it when there is no room below inside `bounds` less
/// [`MENU_MARGIN`], then kept inside them, as narrow as it must be to fit.
/// A narrower tooltip for the same anchor always lies within a wider one.
#[must_use]
pub fn tooltip_rect(anchor: Rect, width: i32, bounds: Rect) -> Rect {
    let width = width.min(bounds.width() - 2 * MENU_MARGIN);
    let below = anchor.bottom() + TOOLTIP_GAP;
    let y = if below + TOOLTIP_HEIGHT <= bounds.bottom() - MENU_MARGIN {
        below
    } else {
        anchor.y() - TOOLTIP_GAP - TOOLTIP_HEIGHT
    };
    let x = anchor.x() + (anchor.width() - width) / 2;
    Rect::new_clamped(
        keep_inside(x, width, (bounds.x(), bounds.right())),
        keep_inside(y, TOOLTIP_HEIGHT, (bounds.y(), bounds.bottom())),
        width,
        TOOLTIP_HEIGHT,
    )
}

/// A toast `width` wide at the foot of `area`, centered, [`TOAST_MARGIN`]
/// above its edge and as narrow as it must be to fit. A narrower toast in
/// the same area always lies within a wider one.
#[must_use]
pub fn toast_rect(width: i32, area: Rect) -> Rect {
    let width = width.min(area.width() - 2 * TOAST_MARGIN);
    Rect::new_clamped(
        area.x() + (area.width() - width) / 2,
        area.bottom() - TOAST_MARGIN - TOAST_HEIGHT,
        width,
        TOAST_HEIGHT,
    )
}

/// The wait before a tooltip shows: once the pointer has rested on one
/// target for [`TOOLTIP_DWELL`]. Moving onto another target starts the wait
/// again; moving off, a press or a key cancels it, until the pointer moves
/// onto a target anew. It is a single deadline: nothing waits while
/// nothing is pointed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dwell<T> {
    /// What the pointer rests on.
    target: Option<T>,
    /// When its tooltip shows, while it waits.
    due: Option<Instant>,
    /// Whether its tooltip shows.
    shown: bool,
}

impl<T> Default for Dwell<T> {
    fn default() -> Self {
        Self {
            target: None,
            due: None,
            shown: false,
        }
    }
}

impl<T: Copy + PartialEq> Dwell<T> {
    /// The pointer rests on `target`, or on nothing, at `now`: a new target
    /// waits [`TOOLTIP_DWELL`] from now. Returns whether a tooltip that
    /// showed went away.
    pub fn hover(&mut self, target: Option<T>, now: Instant) -> bool {
        if target == self.target {
            return false;
        }
        let shown = self.shown;
        *self = Self {
            target,
            due: target.map(|_| now + TOOLTIP_DWELL),
            shown: false,
        };
        shown
    }

    /// A press or a key: the tooltip goes away, and none shows until the
    /// pointer moves onto a target anew. Returns whether one showed.
    pub fn cancel(&mut self) -> bool {
        self.due = None;
        std::mem::take(&mut self.shown)
    }

    /// Shows the tooltip once it is due at `now`. Returns whether it just
    /// showed.
    pub fn wake(&mut self, now: Instant) -> bool {
        if self.due.is_none_or(|due| now < due) {
            return false;
        }
        self.due = None;
        self.shown = true;
        true
    }

    /// When the tooltip shows, while it waits.
    #[must_use]
    pub const fn deadline(&self) -> Option<Instant> {
        self.due
    }

    /// What the pointer rests on, whether or not its tooltip shows yet.
    #[must_use]
    pub const fn target(&self) -> Option<T> {
        self.target
    }

    /// The target whose tooltip shows.
    #[must_use]
    pub fn shown(&self) -> Option<T> {
        self.target.filter(|_| self.shown)
    }
}

/// The `index`th line's row in a menu `card` of lines `heights` tall.
#[must_use]
pub fn menu_row_rect(card: Rect, heights: &[i32], index: usize) -> Option<Rect> {
    menu_row_rect_scrolled(card, heights, index, 0)
}

/// The visible part of the `index`th line's row in a menu `card` scrolled
/// down by `scroll`, or `None` when scrolled outside the card's inner area.
#[must_use]
pub fn menu_row_rect_scrolled(
    card: Rect,
    heights: &[i32],
    index: usize,
    scroll: i32,
) -> Option<Rect> {
    let height = *heights.get(index)?;
    let above: i32 = heights.iter().take(index).sum();
    let row = Rect::new_clamped(
        card.x() + MENU_PADDING,
        card.y() + MENU_PADDING + above - scroll,
        card.width() - 2 * MENU_PADDING,
        height,
    );
    if scroll == 0 && menu_content_height(heights) <= card.height() {
        return Some(row);
    }
    let viewport = Rect::new_clamped(
        card.x() + MENU_PADDING,
        card.y() + MENU_PADDING,
        card.width() - 2 * MENU_PADDING,
        card.height() - 2 * MENU_PADDING,
    );
    row.intersect(viewport)
}

/// A segmented control's thumb at `selected` among `segments`: on one, or
/// between the two it slides between.
fn thumb_rect(segments: &[Option<Rect>], selected: f32) -> Option<Rect> {
    let last = segments.len().checked_sub(1)?;
    let selected = selected.clamp(0.0, to_f32(i32::try_from(last).unwrap_or(i32::MAX)));
    let from = usize::try_from(to_i32(selected.floor())).unwrap_or(0);
    let to = usize::try_from(to_i32(selected.ceil())).unwrap_or(0);
    let (from, to) = (segments.get(from).copied()??, segments.get(to).copied()??);
    let t = selected.fract();
    let lerp = |a: i32, b: i32| a + to_i32((to_f32(b - a) * t).round());
    Some(Rect::new_clamped(
        lerp(from.x(), to.x()),
        from.y(),
        lerp(from.width(), to.width()),
        from.height(),
    ))
}

/// Where the Properties card has its parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PropertiesLayout {
    /// The card.
    pub card: Rect,
    /// Its Close button, at its bottom right.
    pub close: Rect,
}

impl PropertiesLayout {
    /// The same parts moved by `dx`, `dy`.
    #[must_use]
    pub const fn translate(self, dx: i32, dy: i32) -> Self {
        Self {
            card: self.card.translate(dx, dy),
            close: self.close.translate(dx, dy),
        }
    }
}

/// The Properties card of `rows` info rows, centered in `area` and kept
/// inside it: [`PROPERTIES_WIDTH`] wide, its title, the rows, and the
/// Close button under them.
#[must_use]
pub fn properties_layout(area: Rect, rows: usize) -> PropertiesLayout {
    let rows = i32::try_from(rows).unwrap_or(0);
    let width = PROPERTIES_WIDTH.min(area.width() - 2 * MENU_MARGIN);
    let height = CARD_INSET
        + PROPERTIES_TITLE
        + rows * INFO_ROW
        + PROPERTIES_BUTTON_GAP
        + CONTROL_HEIGHT
        + CARD_INSET;
    let card = Rect::new_clamped(
        area.x() + (area.width() - width) / 2,
        area.y() + ((area.height() - height) / 2).max(0),
        width,
        height,
    );
    let close = Rect::new_clamped(
        card.right() - CARD_INSET - PROPERTIES_BUTTON,
        card.bottom() - CARD_INSET - CONTROL_HEIGHT,
        PROPERTIES_BUTTON,
        CONTROL_HEIGHT,
    );
    PropertiesLayout { card, close }
}

/// How much of its color a dimmed menu item or disabled button keeps.
const DIMMED_ALPHA: u8 = 120;
/// An empty list's group: its chip, and its height, lifted a little
/// above center to look centered.
const EMPTY_CHIP: i32 = 40;
const EMPTY_GROUP: i32 = 88;
const EMPTY_LIFT: i32 = 8;
/// A faint shadow line under raised controls, and a toggle's knob shadow.
const RAISED_EDGE: ColorU8 = ColorU8::from_rgba(0, 0, 0, 31);
/// The hairline around raised parts in the light scheme.
const LIGHT_EDGE: ColorU8 = ColorU8::from_rgba(0, 0, 0, 15);

/// Draws controls into a pixmap and records their click targets.
#[derive(Debug)]
pub struct Ui<'a, A> {
    pixmap: &'a mut Pixmap,
    labels: &'a mut LabelCache,
    /// The colors.
    pub palette: Palette,
    /// Where the pixmap's top-left corner sits in the window.
    origin: (i32, i32),
    /// The part of the window the pixmap shows; nothing outside is hit.
    clip: Rect,
    /// The pointer, in window coordinates.
    pointer: Option<(i32, i32)>,
    /// The target the button went down on, which looks pressed while the
    /// pointer stays on it and acts if it is let go there.
    pressed: Option<A>,
    hits: &'a mut Vec<(Rect, A)>,
}

impl<'a, A: Copy + PartialEq> Ui<'a, A> {
    /// Draws into `pixmap`, shown at `origin` in the window and visible
    /// within `clip`; click targets go to `hits`, in window coordinates.
    pub fn new(
        pixmap: &'a mut Pixmap,
        labels: &'a mut LabelCache,
        palette: Palette,
        origin: (i32, i32),
        clip: Rect,
        pointer: Option<(i32, i32)>,
        hits: &'a mut Vec<(Rect, A)>,
    ) -> Self {
        Self {
            pixmap,
            labels,
            palette,
            origin,
            clip,
            pointer,
            pressed: None,
            hits,
        }
    }

    /// Draws the target for `pressed` pressed while the pointer is on it.
    #[must_use]
    pub fn with_pressed(mut self, pressed: Option<A>) -> Self {
        self.pressed = pressed;
        self
    }

    /// The pixmap being drawn, at [`Ui::scale`] pixels to a screen pixel.
    pub fn pixmap(&mut self) -> &mut Pixmap {
        self.pixmap
    }

    /// The screen's scale: the pixmap's pixels to one of the screen's.
    #[must_use]
    pub fn scale(&self) -> i32 {
        self.labels.scale()
    }

    /// Maps screen pixels to the pixmap's.
    #[must_use]
    pub fn transform(&self) -> Transform {
        let scale = to_f32(self.scale());
        Transform::from_scale(scale, scale)
    }

    /// Draws `icon` filling the square `rect`, at `opacity`.
    pub fn app_icon_faded(&mut self, icon: &AppIcon, rect: Rect, opacity: f32) {
        let transform = self.transform();
        icon.draw_faded(
            self.pixmap,
            self.labels,
            rect,
            (self.palette.dark, opacity),
            transform,
        );
    }

    /// Draws `kind` centered at `center`.
    pub fn glyph(&mut self, kind: Glyph, center: (i32, i32), color: ColorU8) {
        let scale = self.scale();
        icons::glyph(self.pixmap, kind, center, color, scale);
    }

    /// Records `rect` as a click target for `action`, and whether the
    /// pointer is over it.
    pub fn hit(&mut self, rect: Rect, action: A) -> bool {
        let Some(visible) = rect
            .translate(self.origin.0, self.origin.1)
            .intersect(self.clip)
        else {
            return false;
        };
        self.hits.push((visible, action));
        self.pointer.is_some_and(|(x, y)| visible.contains(x, y))
    }

    /// Records `rect` as a click target for `action`, as [`Ui::hit`] does,
    /// and whether the pointer is over it and whether it is pressed on it.
    fn press(&mut self, rect: Rect, action: A) -> (bool, bool) {
        let hovered = self.hit(rect, action);
        (hovered, hovered && self.pressed == Some(action))
    }

    /// Fills `rect` with rounded corners.
    pub fn fill(&mut self, rect: Rect, radius: f32, color: ColorU8) {
        let transform = self.transform();
        draw::fill_rounded(self.pixmap, rect, [radius; 4], color, transform);
    }

    /// A one pixel line just inside `rect`'s rounded edge.
    pub fn outline(&mut self, rect: Rect, radius: f32, color: ColorU8) {
        let transform = self.transform();
        draw::stroke_rounded(self.pixmap, rect, [radius; 4], 1.0, color, transform);
    }

    /// `text` with its top-left corner at `x`, `y`, cut to `max_width`;
    /// its size, or nothing when nothing fits.
    pub fn label(
        &mut self,
        text: &str,
        (x, y): (i32, i32),
        style: TextStyle,
        color: ColorU8,
        max_width: i32,
    ) -> (i32, i32) {
        match self.labels.get(text, style, color, max_width) {
            Some(label) => {
                label.draw(self.pixmap, x, y);
                (label.width(), label.height())
            }
            None => (0, 0),
        }
    }

    /// `text` from `x`, its capital letters centered on `center_y`, cut to
    /// `max_width`; its width, or 0 when nothing fits.
    pub fn label_centered(
        &mut self,
        text: &str,
        (x, center_y): (i32, i32),
        style: TextStyle,
        color: ColorU8,
        max_width: i32,
    ) -> i32 {
        match self.labels.get(text, style, color, max_width) {
            Some(label) => {
                label.draw_centered(self.pixmap, x, center_y);
                label.width()
            }
            None => 0,
        }
    }

    /// `text` centered vertically in `rect`, from its left edge or
    /// centered in it too.
    pub fn label_in(
        &mut self,
        text: &str,
        rect: Rect,
        style: TextStyle,
        color: ColorU8,
        center: bool,
    ) {
        let Some(label) = self.labels.get(text, style, color, rect.width()) else {
            return;
        };
        let x = if center {
            rect.x() + (rect.width() - label.width()) / 2
        } else {
            rect.x()
        };
        let y = rect.y() + (rect.height() - label.height()) / 2;
        label.draw(self.pixmap, x, y);
    }

    /// The width `text` takes in `style`.
    pub fn text_width(&mut self, text: &str, style: TextStyle) -> i32 {
        self.labels
            .get(text, style, self.palette.text, i32::MAX)
            .map_or(0, Label::width)
    }

    /// A sidebar entry, `NAV_ITEM_HEIGHT` tall: lit when hovered, and when
    /// `selected` filled with an accent mark at its left edge. Its label
    /// starts 40 pixels in; returns the color to draw its icon in, 20
    /// pixels in.
    pub fn nav_item(&mut self, rect: Rect, text: &str, selected: bool, action: A) -> ColorU8 {
        let (hovered, pressed) = self.press(rect, action);
        let palette = self.palette;
        let center_y = rect.y() + rect.height() / 2;
        let radius = to_f32(PILL_RADIUS);
        if pressed {
            self.fill(rect, radius, palette.pressed);
        }
        if selected {
            self.fill(rect, radius, palette.hover);
            self.fill(
                Rect::new_clamped(rect.x(), center_y - 8, 3, 16),
                1.5,
                palette.accent,
            );
        } else if hovered {
            let faint = with_alpha(palette.hover, palette.hover.alpha() * 2 / 3);
            self.fill(rect, radius, faint);
        }
        let style = if selected { STRONG } else { BODY };
        self.label_centered(
            text,
            (rect.x() + 40, center_y),
            style,
            palette.text,
            rect.width() - 48,
        );
        if selected {
            palette.accent
        } else {
            with_alpha(palette.text, 200)
        }
    }

    /// A section heading, its capitals centered on `center_y`.
    pub fn heading(&mut self, text: &str, (x, center_y): (i32, i32), max_width: i32) {
        let color = self.palette.text;
        self.label_centered(text, (x, center_y), HEADING, color, max_width);
    }

    /// The sidebar's entries from the top of a sidebar `width` wide, each
    /// with its glyph: the `selected` one filled, and clicking one runs its
    /// action. Returns where the next entry would start.
    pub fn sidebar(&mut self, width: i32, items: &[(Glyph, &str, A)], selected: usize) -> i32 {
        self.sidebar_from(8, width, items, selected)
    }

    /// The sidebar's entries as [`Ui::sidebar`] has them, from `y`.
    pub fn sidebar_from(
        &mut self,
        mut y: i32,
        width: i32,
        items: &[(Glyph, &str, A)],
        selected: usize,
    ) -> i32 {
        for (index, &(glyph, text, action)) in items.iter().enumerate() {
            let rect = Rect::new_clamped(8, y, width - 16, NAV_ITEM_HEIGHT);
            let color = self.nav_item(rect, text, index == selected, action);
            let center = (rect.x() + 20, rect.y() + NAV_ITEM_HEIGHT / 2);
            self.glyph(glyph, center, color);
            y += NAV_ITEM_HEIGHT + NAV_ITEM_GAP;
        }
        y
    }

    /// A page's title on a line from `top`; returns where that line ends.
    pub fn page_title(&mut self, text: &str, left: i32, top: i32, width: i32) -> i32 {
        let color = self.palette.text;
        let center_y = top + PAGE_TITLE_LINE / 2;
        self.label_centered(text, (left, center_y), PAGE_TITLE, color, width);
        top + PAGE_TITLE_LINE
    }

    /// A section's heading [`SECTION_GAP`] below `y`; returns where its
    /// card starts under it.
    pub fn section(&mut self, text: &str, left: i32, y: i32, width: i32) -> i32 {
        let y = y + SECTION_GAP;
        self.heading(text, (left + 4, y + SECTION_LINE / 2), width);
        y + SECTION_LINE + SECTION_BELOW
    }

    /// A card row from `at`, [`ROW_HEIGHT`] tall with only a title or
    /// [`TALL_ROW_HEIGHT`] with a description under it; returns where its
    /// control of `size` goes, on the right, vertically centered.
    pub fn row(
        &mut self,
        at: (i32, i32),
        width: i32,
        title: &str,
        description: Option<&str>,
        size: (i32, i32),
    ) -> Rect {
        self.row_or_disabled(at, width, title, description, size, true)
    }

    /// As [`Self::row`], muting its title and description when `enabled` is
    /// `false` so a locked setting reads as disabled at a glance.
    pub fn row_or_disabled(
        &mut self,
        at: (i32, i32),
        width: i32,
        title: &str,
        description: Option<&str>,
        size: (i32, i32),
        enabled: bool,
    ) -> Rect {
        let palette = self.palette;
        let (left, y) = at;
        let height = if description.is_some() {
            TALL_ROW_HEIGHT
        } else {
            ROW_HEIGHT
        };
        let control_width = size.0.min(width - 2 * CARD_INSET);
        let control = Rect::new_clamped(
            left + width - CARD_INSET - control_width,
            y + (height - size.1) / 2,
            control_width,
            size.1,
        );
        let room = control.x() - left - 2 * CARD_INSET;
        // With a description, the pair is centered: a 16 pixel title line,
        // 2 pixels, and a 15 pixel description line.
        let title_y = if description.is_some() {
            y + height / 2 - 9
        } else {
            y + height / 2
        };
        let title_color = if enabled {
            palette.text
        } else {
            palette.text_muted
        };
        let desc_color = if enabled {
            palette.text_muted
        } else {
            with_alpha(palette.text_muted, 160)
        };
        self.label_centered(
            title,
            (left + CARD_INSET, title_y),
            STRONG,
            title_color,
            room,
        );
        if let Some(description) = description {
            let at = (left + CARD_INSET, y + height / 2 + 9);
            self.label_centered(description, at, CAPTION, desc_color, room);
        }
        control
    }

    /// A card of read-only rows from `y`, each a label on the left and its
    /// value on the right; returns where it ends.
    pub fn info_card(&mut self, left: i32, y: i32, width: i32, rows: &[(&str, String)]) -> i32 {
        let height = i32::try_from(rows.len()).unwrap_or(0) * INFO_ROW;
        self.card(Rect::new_clamped(left, y, width, height));
        self.info_rows(left, y, width, rows)
    }

    /// An info card's rows from `y`, without the card; returns where they
    /// end.
    fn info_rows(&mut self, left: i32, y: i32, width: i32, rows: &[(&str, String)]) -> i32 {
        let palette = self.palette;
        let height = i32::try_from(rows.len()).unwrap_or(0) * INFO_ROW;
        let value_style = BODY.tabular();
        let half = (width - 2 * CARD_INSET) / 2;
        for (index, (label, value)) in (0..).zip(rows) {
            let top = y + index * INFO_ROW;
            if index > 0 {
                self.divider(left + CARD_INSET, top, width - 2 * CARD_INSET);
            }
            let center_y = top + INFO_ROW / 2;
            let at = (left + CARD_INSET, center_y);
            self.label_centered(label, at, BODY, palette.text_muted, half);
            let value_width = self
                .text_width(value, value_style)
                .min(width - 2 * CARD_INSET - half);
            let at = (left + width - CARD_INSET - value_width, center_y);
            self.label_centered(value, at, value_style, palette.text, value_width);
        }
        y + height
    }

    /// The Properties card in `layout`, a modal popover raised as a
    /// menu's card is: its title, an info card's `rows` and a Close button
    /// that runs `close`.
    pub fn properties_card(&mut self, layout: PropertiesLayout, rows: &[(&str, String)], close: A) {
        let card = layout.card;
        self.menu_card(card);
        let inner = card.width() - 2 * CARD_INSET;
        let title_y = card.y() + CARD_INSET + PROPERTIES_TITLE / 2;
        self.heading("Properties", (card.x() + CARD_INSET, title_y), inner);
        let top = card.y() + CARD_INSET + PROPERTIES_TITLE;
        self.info_rows(card.x(), top, card.width(), rows);
        self.button(layout.close, "Close", close);
    }

    /// A card: a raised surface with a hairline edge.
    pub fn card(&mut self, rect: Rect) {
        let palette = self.palette;
        let radius = to_f32(CARD_RADIUS);
        self.fill(rect, radius, palette.card);
        self.outline(rect, radius, palette.border);
    }

    /// A hairline between rows of a card.
    pub fn divider(&mut self, x: i32, y: i32, width: i32) {
        let transform = self.transform();
        let color = self.palette.border;
        draw::fill_rect(
            self.pixmap,
            Rect::new_clamped(x, y, width, 1),
            color,
            transform,
        );
    }

    /// A toggle switch with its top-left corner at `at`; `position` runs
    /// from 0 (off) to 1 (on), in between while it slides.
    pub fn toggle(&mut self, at: (i32, i32), position: f32, action: A) {
        self.toggle_or_disabled(at, position, Some(action));
    }

    /// A toggle switch with its top-left corner at `at`; without an action it
    /// is disabled: dimmed and never hit.
    pub fn toggle_or_disabled(&mut self, at: (i32, i32), position: f32, action: Option<A>) {
        let rect = Rect::new_clamped(at.0, at.1, TOGGLE_SIZE.0, TOGGLE_SIZE.1);
        let enabled = action.is_some();
        if let Some(action) = action {
            self.hit(rect, action);
        }
        let palette = self.palette;
        let off = if palette.dark {
            rgb(0x3A, 0x3A, 0x40)
        } else {
            rgb(0xE4, 0xE4, 0xE8)
        };
        let position = position.clamp(0.0, 1.0);
        let half = to_f32(TOGGLE_SIZE.1) / 2.0;
        let track = mix(off, palette.accent, position);
        let track = if enabled {
            track
        } else {
            with_alpha(track, DIMMED_ALPHA)
        };
        self.fill(rect, half, track);
        let knob = 9.0;
        let travel = to_f32(TOGGLE_SIZE.0) - 2.0 * (knob + 2.0);
        let center = (
            to_f32(rect.x()) + 2.0 + knob + travel * position,
            to_f32(rect.y()) + half,
        );
        let transform = self.transform();
        draw::fill_circle(
            self.pixmap,
            (center.0, center.1 + 1.0),
            knob + 0.5,
            ColorU8::from_rgba(0, 0, 0, if enabled { 36 } else { 18 }),
            transform,
        );
        let knob_fill = if enabled {
            WHITE
        } else {
            with_alpha(WHITE, 190)
        };
        draw::fill_circle(self.pixmap, center, knob, knob_fill, transform);
        if !palette.dark {
            draw::stroke_circle(self.pixmap, center, knob - 0.5, 1.0, LIGHT_EDGE, transform);
        }
    }

    /// The width a segmented control of `options` takes, each led by its
    /// glyph in `glyphs` when there are any.
    pub fn segmented_width(&mut self, options: &[&str], glyphs: &[Glyph]) -> i32 {
        options
            .iter()
            .enumerate()
            .map(|(index, option)| self.segment_width(option, glyphs.get(index).is_some()))
            .sum::<i32>()
            + 2 * SEGMENT_INSET
    }

    /// A segment's natural width: its glyph, label and padding.
    fn segment_width(&mut self, option: &str, glyph: bool) -> i32 {
        let lead = if glyph {
            SEGMENT_START + SEGMENT_GLYPH + SEGMENT_GLYPH_GAP
        } else {
            SEGMENT_PADDING
        };
        lead + self.text_width(option, STRONG) + SEGMENT_PADDING
    }

    /// A segmented control in `rect`, from its left edge: a track with one
    /// segment per option, each as wide as its label and led by its glyph
    /// in `glyphs` when there are any, the `selected` one under a raised
    /// thumb [`SEGMENT_INSET`] inside the track. `selected` is fractional
    /// while the thumb slides from one option to another. When `rect` is
    /// narrower than that, the segments shrink alike to fit it, their
    /// labels cut short. Clicking option `i` runs `action(i)`.
    pub fn segmented(
        &mut self,
        rect: Rect,
        options: &[&str],
        glyphs: &[Glyph],
        selected: f32,
        action: impl Fn(usize) -> A,
    ) {
        self.segmented_or_disabled(rect, options, glyphs, selected, Some(&action));
    }

    /// As [`Self::segmented`]; without `action` it is disabled: dimmed and
    /// never hit.
    pub fn segmented_or_disabled(
        &mut self,
        rect: Rect,
        options: &[&str],
        glyphs: &[Glyph],
        selected: f32,
        action: Option<&impl Fn(usize) -> A>,
    ) {
        let palette = self.palette;
        let enabled = action.is_some();
        let track = if enabled {
            palette.hover
        } else {
            with_alpha(palette.hover, palette.hover.alpha() * 2 / 3)
        };
        self.fill(rect, to_f32(CONTROL_RADIUS), track);
        let widths: Vec<i32> = options
            .iter()
            .enumerate()
            .map(|(index, option)| self.segment_width(option, glyphs.get(index).is_some()))
            .collect();
        let total: i32 = widths.iter().sum();
        let room = (rect.width() - 2 * SEGMENT_INSET).max(0);
        // Each segment's edges, from the natural widths' running sum.
        let fit = |end: i32| {
            if total > room {
                end * room / total
            } else {
                end
            }
        };
        let thumb = to_f32(SEGMENT_THUMB_RADIUS);
        let mut end = 0;
        let segments: Vec<Option<Rect>> = widths
            .iter()
            .map(|width| {
                let left = fit(end);
                end += width;
                Rect::new(
                    rect.x() + SEGMENT_INSET + left,
                    rect.y() + SEGMENT_INSET,
                    fit(end) - left,
                    rect.height() - 2 * SEGMENT_INSET,
                )
            })
            .collect();
        let states: Vec<(bool, bool)> = (0..)
            .zip(&segments)
            .map(|(position, segment)| match (segment, action) {
                (Some(segment), Some(action)) => self.press(*segment, action(position)),
                _ => (false, false),
            })
            .collect();
        let chosen = to_i32(selected.round());
        for ((position, segment), &(_, pressed)) in (0..).zip(&segments).zip(&states) {
            if let Some(segment) = segment.filter(|_| pressed && position != chosen) {
                self.fill(segment, thumb, palette.pressed);
            }
        }
        if let Some(segment) = thumb_rect(&segments, selected) {
            if palette.dark {
                self.fill(
                    segment,
                    thumb,
                    ColorU8::from_rgba(255, 255, 255, if enabled { 26 } else { 14 }),
                );
            } else if enabled {
                self.fill(segment.translate(0, 1), thumb, LIGHT_EDGE);
                self.fill(segment, thumb, palette.card);
                self.outline(segment, thumb, LIGHT_EDGE);
            } else {
                self.fill(segment, thumb, with_alpha(palette.card, 165));
                self.outline(segment, thumb, with_alpha(LIGHT_EDGE, 10));
            }
        }
        for (((position, option), segment), &(hovered, _)) in
            (0..).zip(options).zip(&segments).zip(&states)
        {
            let Some(segment) = *segment else {
                continue;
            };
            let color = if !enabled {
                if position == chosen {
                    palette.text_muted
                } else {
                    with_alpha(palette.text_muted, DIMMED_ALPHA)
                }
            } else if position == chosen {
                palette.text
            } else if hovered {
                with_alpha(palette.text, 217)
            } else {
                palette.text_muted
            };
            let glyph = usize::try_from(position)
                .ok()
                .and_then(|position| glyphs.get(position).copied());
            self.segment_content(segment, option, glyph, (STRONG, color));
        }
    }

    /// A segment's glyph and label, centered as a group in `segment`, the
    /// label cut short to keep clear of its round ends.
    fn segment_content(
        &mut self,
        segment: Rect,
        option: &str,
        glyph: Option<Glyph>,
        (style, color): (TextStyle, ColorU8),
    ) {
        let lead = glyph.map_or(0, |_| SEGMENT_GLYPH + SEGMENT_GLYPH_GAP);
        let room = (segment.width() - 2 * CONTROL_RADIUS - lead).max(0);
        let Some(label) = self.labels.get(option, style, color, room) else {
            return;
        };
        let label = label.clone();
        let label_width = label.width();
        let x = segment.x() + (segment.width() - lead - label_width) / 2;
        let center_y = segment.y() + segment.height() / 2;
        if let Some(glyph) = glyph {
            self.glyph(glyph, (x + SEGMENT_GLYPH / 2, center_y), color);
        }
        label.draw_centered(self.pixmap, x + lead, center_y);
    }

    /// A color swatch of `radius` around `center`, ringed in its color
    /// when `selected`.
    pub fn swatch(
        &mut self,
        center: (i32, i32),
        radius: i32,
        color: ColorU8,
        selected: bool,
        action: A,
    ) {
        self.swatch_or_disabled(center, radius, color, selected, Some(action));
    }

    /// As [`Self::swatch`]; without an action it is disabled: dimmed and never
    /// hit.
    pub fn swatch_or_disabled(
        &mut self,
        center: (i32, i32),
        radius: i32,
        color: ColorU8,
        selected: bool,
        action: Option<A>,
    ) {
        let rect = Rect::new_clamped(
            center.0 - radius - 4,
            center.1 - radius - 4,
            2 * radius + 8,
            2 * radius + 8,
        );
        let enabled = action.is_some();
        let (hovered, pressed) = action.map_or((false, false), |action| self.press(rect, action));
        let (x, y) = (to_f32(center.0), to_f32(center.1));
        let transform = self.transform();
        let draw_color = if enabled {
            color
        } else {
            with_alpha(color, DIMMED_ALPHA)
        };
        let ring = match (selected, hovered) {
            (true, _) => Some(draw_color),
            (false, true) => Some(with_alpha(self.palette.text, 38)),
            (false, false) => None,
        };
        if let Some(ring) = ring {
            let reach = to_f32(radius) + 4.0;
            draw::stroke_circle(self.pixmap, (x, y), reach, 2.0, ring, transform);
        }
        // Pressed, it sinks a pixel into its ring.
        let radius = to_f32(radius - i32::from(pressed));
        draw::fill_circle(self.pixmap, (x, y), radius, draw_color, transform);
        let edge = ColorU8::from_rgba(0, 0, 0, if enabled { 31 } else { 16 });
        draw::stroke_circle(self.pixmap, (x, y), radius - 0.5, 1.0, edge, transform);
    }

    /// A check mark `size` pixels across around `center`.
    pub fn check(&mut self, (x, y): (f32, f32), size: f32, color: ColorU8) {
        self.mark(
            [
                (x - size * 0.42, y + size * 0.02),
                (x - size * 0.12, y + size * 0.32),
                (x + size * 0.42, y - size * 0.3),
            ],
            size,
            color,
        );
    }

    /// A chevron pointing right, `size` pixels tall around `center`, in
    /// a check mark's stroke.
    pub fn chevron(&mut self, (x, y): (f32, f32), size: f32, color: ColorU8) {
        let half = size / 2.0;
        self.mark(
            [
                (x - half / 2.0, y - half),
                (x + half / 2.0, y),
                (x - half / 2.0, y + half),
            ],
            size,
            color,
        );
    }

    /// An empty list's chip with `glyph` on it, its title and subtitle,
    /// centered in a list `size` big from the top-left corner.
    pub fn empty_state(
        &mut self,
        (width, height): (i32, i32),
        glyph: Glyph,
        (title, subtitle): (&str, &str),
    ) {
        let palette = self.palette;
        let top = (height - EMPTY_GROUP) / 2 - EMPTY_LIFT;
        let chip = Rect::new_clamped((width - EMPTY_CHIP) / 2, top, EMPTY_CHIP, EMPTY_CHIP);
        self.fill(chip, to_f32(CARD_RADIUS), palette.hover);
        let center = (chip.x() + EMPTY_CHIP / 2, chip.y() + EMPTY_CHIP / 2);
        self.glyph(glyph, center, palette.text_muted);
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
            let text_width = self.text_width(text, style).min(room);
            self.label_centered(
                text,
                ((width - text_width) / 2, center_y),
                style,
                color,
                room,
            );
        }
    }

    /// The small arrow a link's icon, filling `icon`, wears at its lower
    /// left corner, as an alias does; faded by half when `faded`.
    pub fn link_badge(&mut self, icon: Rect, faded: bool) {
        let palette = self.palette;
        let fade = |color: ColorU8| {
            if faded {
                with_alpha(color, color.alpha() / 2)
            } else {
                color
            }
        };
        let transform = self.transform();
        let radius = (to_f32(icon.width()) * 0.3).max(4.5);
        let (x, y) = (
            to_f32(icon.x()) + radius - 1.5,
            to_f32(icon.bottom()) - radius + 1.5,
        );
        draw::fill_circle(self.pixmap, (x, y), radius, fade(palette.card), transform);
        let edge = fade(palette.border);
        draw::stroke_circle(self.pixmap, (x, y), radius - 0.5, 1.0, edge, transform);
        // An arrow out to the upper right.
        let reach = radius * 0.42;
        let mut path = PathBuilder::new();
        path.move_to(x - reach, y + reach);
        path.line_to(x + reach, y - reach);
        path.move_to(x - reach * 0.15, y - reach);
        path.line_to(x + reach, y - reach);
        path.line_to(x + reach, y + reach * 0.15);
        if let Some(path) = path.finish() {
            let stroke = Stroke {
                width: 1.25,
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Stroke::default()
            };
            let color = draw::solid(fade(palette.text));
            self.pixmap
                .stroke_path(&path, &color, &stroke, transform, None);
        }
    }

    /// Strokes the line through `points` of a mark `size` pixels across,
    /// rounded, as wide as a check mark of that size.
    fn mark(&mut self, points: [(f32, f32); 3], size: f32, color: ColorU8) {
        let transform = self.transform();
        let [(x0, y0), (x1, y1), (x2, y2)] = points;
        let mut path = PathBuilder::new();
        path.move_to(x0, y0);
        path.line_to(x1, y1);
        path.line_to(x2, y2);
        if let Some(path) = path.finish() {
            let stroke = Stroke {
                width: (size / 6.0).clamp(1.5, 2.0),
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Stroke::default()
            };
            self.pixmap
                .stroke_path(&path, &draw::solid(color), &stroke, transform, None);
        }
    }

    /// The width a button labelled `text` takes.
    pub fn button_width(&mut self, text: &str) -> i32 {
        self.text_width(text, STRONG) + 2 * SEGMENT_PADDING
    }

    /// A raised button filling `rect`.
    pub fn button(&mut self, rect: Rect, text: &str, action: A) {
        self.button_or_disabled(rect, text, Some(action));
    }

    /// A raised button filling `rect`; without an action it is disabled:
    /// flat, its label faint, and never hit.
    pub fn button_or_disabled(&mut self, rect: Rect, text: &str, action: Option<A>) {
        let (hovered, pressed) = action.map_or((false, false), |action| self.press(rect, action));
        let palette = self.palette;
        let radius = to_f32(CONTROL_RADIUS);
        if action.is_some() {
            self.fill(rect.translate(0, 1), radius, RAISED_EDGE);
            self.fill(rect, radius, palette.card);
        }
        if pressed {
            self.fill(rect, radius, palette.pressed);
        } else if hovered {
            self.fill(rect, radius, palette.hover);
        }
        self.outline(rect, radius, palette.border);
        let color = if action.is_some() {
            palette.text
        } else {
            with_alpha(palette.text_muted, DIMMED_ALPHA)
        };
        self.label_in(text, rect, STRONG, color, true);
    }

    /// The button that does what a window is for, filling `rect`: raised
    /// in the accent, a little lighter when hovered and darker while
    /// pressed, its label in the accent's text color.
    pub fn primary_button(&mut self, rect: Rect, text: &str, action: A) {
        let (hovered, pressed) = self.press(rect, action);
        let palette = self.palette;
        let radius = to_f32(CONTROL_RADIUS);
        let fill = if pressed {
            mix(palette.accent, rgb(0, 0, 0), 0.16)
        } else if hovered {
            mix(palette.accent, WHITE, 0.1)
        } else {
            palette.accent
        };
        self.fill(rect.translate(0, 1), radius, RAISED_EDGE);
        self.fill(rect, radius, fill);
        self.label_in(text, rect, STRONG, palette.on_accent, true);
    }

    /// A pill progress bar filling `rect`: `fraction` of it in the accent
    /// from its left, at least a round dot once anything is done; or, with
    /// no fraction to show, a third of it gliding across at `phase`, from 0
    /// at its left to 1 at its right ([`progress_phase`]).
    pub fn progress_bar(&mut self, rect: Rect, fraction: Option<f32>, phase: f32) {
        let palette = self.palette;
        let (width, height) = (rect.width(), rect.height());
        let radius = to_f32(height) / 2.0;
        self.fill(rect, radius, with_alpha(palette.text, 28));
        let (x, fill) = match fraction {
            Some(fraction) if fraction > 0.0 => {
                let done = to_i32((to_f32(width) * fraction.min(1.0)).round());
                (rect.x(), done.max(height).min(width))
            }
            Some(_) => return,
            None => {
                let pill = (width / 3).max(32).min(width);
                let travel = to_f32(width - pill) * phase.clamp(0.0, 1.0);
                (rect.x() + to_i32(travel.round()), pill)
            }
        };
        let bar = Rect::new_clamped(x, rect.y(), fill, height);
        self.fill(bar, radius, palette.accent);
    }

    /// The width a [`Ui::pill`] of `text` takes.
    pub fn pill_width(&mut self, text: &str) -> i32 {
        self.text_width(text, BADGE) + 16
    }

    /// A small rounded badge from `x`, centered on `center_y` and tinted
    /// with `color`; returns its width.
    pub fn pill(&mut self, text: &str, (x, center_y): (i32, i32), color: ColorU8) -> i32 {
        let width = self.pill_width(text);
        let rect = Rect::new_clamped(x, center_y - 10, width, 20);
        self.fill(rect, 10.0, with_alpha(color, 36));
        self.label_in(text, rect, BADGE, color, true);
        width
    }

    /// A flat square button showing `glyph`: lit when hovered, darker
    /// while pressed, tinted in the accent when `on`. Without an action it
    /// is disabled: faint, and never hit.
    pub fn tool_button(&mut self, rect: Rect, glyph: Glyph, on: bool, action: Option<A>) {
        let palette = self.palette;
        let (hovered, pressed) = match action {
            Some(action) => self.press(rect, action),
            None => (false, false),
        };
        let radius = to_f32(CONTROL_RADIUS);
        if on {
            self.fill(rect, radius, with_alpha(palette.accent, 34));
        }
        if pressed {
            self.fill(rect, radius, palette.pressed);
        } else if hovered {
            self.fill(rect, radius, palette.hover);
        }
        let color = match (action.is_some(), on) {
            (false, _) => with_alpha(palette.text_muted, 96),
            (true, true) => palette.accent,
            (true, false) => with_alpha(palette.text, 200),
        };
        let center = (rect.x() + rect.width() / 2, rect.y() + rect.height() / 2);
        self.glyph(glyph, center, color);
    }

    /// A text field's frame: a quiet well at rest, and when `focused`
    /// [`draw::focused_field`]'s ring.
    pub fn field(&mut self, rect: Rect, radius: i32, focused: bool) {
        let transform = self.transform();
        let palette = self.palette;
        let radius = to_f32(radius);
        if focused {
            let colors = (palette.card, palette.accent);
            draw::focused_field(self.pixmap, rect, radius, colors, transform);
        } else {
            self.fill(rect, radius, palette.hover);
        }
    }

    /// `field`'s line in `inner`, clipped to it: its selection and caret
    /// when `focused`, scrolled to keep the caret in view, or `placeholder`
    /// muted while it is empty. A click waiting in the field is placed on
    /// the nearest character boundary first: only drawing measures text.
    #[cfg(unix)]
    pub fn field_text(
        &mut self,
        inner: Rect,
        field: &mut TextField,
        focused: bool,
        placeholder: &str,
    ) {
        if let Some(window_x) = field.take_click() {
            let x = window_x - inner.x() - self.origin.0;
            let labels = &mut *self.labels;
            let caret = caret_at(field, x, inner.width(), |bytes| {
                labels.cursor_x(field.text(), bytes, BODY)
            });
            field.select(caret..caret);
        }
        self.field_line(inner, field, BODY, focused, placeholder);
    }

    /// `field`'s line in `style`, in `inner` and clipped to it, as
    /// [`Ui::field_text`] draws it, for a field whose clicks are placed
    /// elsewhere.
    #[cfg(unix)]
    pub fn field_line(
        &mut self,
        inner: Rect,
        field: &TextField,
        style: TextStyle,
        focused: bool,
        placeholder: &str,
    ) {
        let palette = self.palette;
        let scale = self.scale();
        let transform = self.transform();
        let shown_inner = inner.scale(scale);
        let (Ok(width), Ok(height)) = (
            u32::try_from(shown_inner.width()),
            u32::try_from(shown_inner.height()),
        ) else {
            return;
        };
        let Some(mut layer) = Pixmap::new(width, height) else {
            return;
        };
        let offset = self.field_offset(field, style, inner.width());
        let center_y = inner.height() / 2;
        let text = field.text();
        let selection = field.selection();
        if focused && !selection.is_empty() {
            let start = self.labels.cursor_x(text, selection.start, style) - offset;
            let end = self.labels.cursor_x(text, selection.end, style) - offset;
            let band_height = SELECTION_HEIGHT.min(inner.height());
            let band =
                Rect::new_clamped(start, center_y - band_height / 2, end - start, band_height);
            let color = with_alpha(palette.accent, 64);
            draw::fill_rounded(&mut layer, band, [2.0; 4], color, transform);
        }
        let (shown, color) = if text.is_empty() {
            (placeholder, palette.text_muted)
        } else {
            (text, palette.text)
        };
        let x = if text.is_empty() { 0 } else { -offset };
        if let Some(label) = self.labels.get(shown, style, color, i32::MAX) {
            // The label already centers its cap height in its line box.
            let y = (inner.height() - label.height()) / 2;
            label.draw(&mut layer, x, y);
        }
        if focused && selection.is_empty() {
            let caret_x = (self.labels.cursor_x(text, field.caret(), style) - offset)
                .min(inner.width() - CARET.0);
            let caret_height = CARET.1.min(inner.height());
            let caret =
                Rect::new_clamped(caret_x, center_y - caret_height / 2, CARET.0, caret_height);
            draw::fill_rect(&mut layer, caret, palette.accent, transform);
        }
        draw::blit(self.pixmap, &layer, shown_inner.x(), shown_inner.y());
    }

    /// How far a field's line in `style` is scrolled left to keep its
    /// caret inside a field `width` wide.
    #[cfg(unix)]
    fn field_offset(&mut self, field: &TextField, style: TextStyle, width: i32) -> i32 {
        line_offset(
            self.labels.cursor_x(field.text(), field.caret(), style),
            width,
        )
    }

    /// A tinted notice of what went wrong, with a button that runs
    /// `dismiss` to close it when there is one.
    pub fn notice(&mut self, rect: Rect, text: &str, dismiss: Option<A>) {
        let palette = self.palette;
        self.fill(rect, to_f32(PILL_RADIUS), with_alpha(palette.close, 30));
        let mut room = rect.inset(12);
        self.notice_text(rect, &mut room, text, dismiss);
    }

    /// A notice as [`Ui::notice`] draws it, as a card of its own: a faint
    /// edge in its tint and an `i` before its text.
    pub fn notice_card(&mut self, rect: Rect, text: &str, dismiss: Option<A>) {
        let palette = self.palette;
        let radius = to_f32(PILL_RADIUS);
        self.fill(rect, radius, with_alpha(palette.close, 24));
        self.outline(rect, radius, with_alpha(palette.close, 72));
        let center_y = rect.y() + rect.height() / 2;
        self.glyph(Glyph::About, (rect.x() + 20, center_y), palette.close);
        let mut room = Rect::new_clamped(
            rect.x() + 36,
            rect.y(),
            rect.width() - 36 - 12,
            rect.height(),
        );
        self.notice_text(rect, &mut room, text, dismiss);
    }

    /// A notice's `text` in `room`, after its dismiss button at the right
    /// of `rect` when there is one.
    fn notice_text(&mut self, rect: Rect, room: &mut Rect, text: &str, dismiss: Option<A>) {
        let palette = self.palette;
        if let Some(dismiss) = dismiss {
            let side = rect.height() - 4;
            let button = Rect::new_clamped(rect.right() - 2 - side, rect.y() + 2, side, side);
            self.tool_button(button, Glyph::Close, false, Some(dismiss));
            *room = Rect::new_clamped(room.x(), room.y(), room.width() - side, room.height());
        }
        self.label_in(text, *room, CAPTION, palette.close, false);
    }

    /// A popup menu of `entries` with its top-left corner at `at`, flipped
    /// left or up when it would cross the window's edge, then kept inside
    /// it; the `highlight`ed entry is lit. Returns the menu's card.
    pub fn menu(
        &mut self,
        at: (i32, i32),
        entries: &[MenuEntry<'_, A>],
        highlight: Option<usize>,
    ) -> Rect {
        self.menu_dimmed(at, entries, highlight, &[])
    }

    /// A popup menu as [`Ui::menu`] draws it, the items on the `dimmed`
    /// lines muted and never hit: what can't be done now, still shown
    /// where the person expects it.
    pub fn menu_dimmed(
        &mut self,
        at: (i32, i32),
        entries: &[MenuEntry<'_, A>],
        highlight: Option<usize>,
        dimmed: &[usize],
    ) -> Rect {
        let width = self.menu_width(entries);
        let card = menu_card_rect(at, self.bounds(), width, &menu_heights(entries));
        self.menu_lines(card, entries, highlight, (0, dimmed));
        card
    }

    /// A submenu of `entries` opened from the row `trigger` of the menu
    /// `parent`, beside it ([`submenu_card_rect`]), scrolled down by `scroll`
    /// when its lines exceed the window; the `highlight`ed entry is lit.
    /// Returns the submenu's card.
    pub fn submenu_scrolled(
        &mut self,
        parent: Rect,
        trigger: Rect,
        entries: &[MenuEntry<'_, A>],
        highlight: Option<usize>,
        scroll: i32,
    ) -> Rect {
        let width = self.menu_width(entries);
        let heights = menu_heights(entries);
        let card = submenu_card_rect(parent, trigger, self.bounds(), width, &heights);
        self.menu_in_scrolled(card, entries, highlight, scroll);
        card
    }

    /// What a popup is kept inside: the visible part of the window, in
    /// pixmap coordinates.
    fn bounds(&self) -> Rect {
        self.clip.translate(-self.origin.0, -self.origin.1)
    }

    /// The width a menu of `entries` takes, within [`MENU_WIDTH`].
    pub fn menu_width(&mut self, entries: &[MenuEntry<'_, A>]) -> i32 {
        menu_width_by(entries, |text, style| self.text_width(text, style))
    }

    /// A popup menu of `entries` in `card`, in pixmap coordinates: a raised
    /// card, each item's label with its shortcut muted on the right, a
    /// chevron on an item opening a submenu, the destructive ones in red,
    /// captions muted and hairlines between groups; the `highlight`ed
    /// entry is lit.
    pub fn menu_in(&mut self, card: Rect, entries: &[MenuEntry<'_, A>], highlight: Option<usize>) {
        self.menu_in_scrolled(card, entries, highlight, 0);
    }

    /// As [`Ui::menu_in`], scrolled down by `scroll` and clipped to `card`'s
    /// inner area with a thin scrollbar when `entries` are taller than `card`.
    pub fn menu_in_scrolled(
        &mut self,
        card: Rect,
        entries: &[MenuEntry<'_, A>],
        highlight: Option<usize>,
        scroll: i32,
    ) {
        self.menu_lines(card, entries, highlight, (scroll, &[]));
    }

    /// As [`Ui::menu_in_scrolled`], the items on the `dimmed` lines muted
    /// and never hit.
    fn menu_lines(
        &mut self,
        card: Rect,
        entries: &[MenuEntry<'_, A>],
        highlight: Option<usize>,
        (scroll, dimmed): (i32, &[usize]),
    ) {
        let heights = menu_heights(entries);
        let content = menu_content_height(&heights);
        let max_scroll = (content - card.height()).max(0);
        let scroll = scroll.clamp(0, max_scroll);
        self.menu_card(card);
        if max_scroll == 0 {
            self.menu_rows(card, &heights, entries, highlight, (0, dimmed));
            return;
        }
        let viewport = Rect::new_clamped(
            card.x() + MENU_PADDING,
            card.y() + MENU_PADDING,
            card.width() - 2 * MENU_PADDING,
            card.height() - 2 * MENU_PADDING,
        );
        let shown = viewport.scale(self.scale());
        let (Ok(width), Ok(height)) = (u32::try_from(shown.width()), u32::try_from(shown.height()))
        else {
            return;
        };
        let Some(mut layer) = Pixmap::new(width, height) else {
            return;
        };
        let inner_card =
            Rect::new_clamped(-MENU_PADDING, -MENU_PADDING, card.width(), card.height());
        let layer_origin = (self.origin.0 + viewport.x(), self.origin.1 + viewport.y());
        let layer_clip = viewport
            .translate(self.origin.0, self.origin.1)
            .intersect(self.clip)
            .unwrap_or_else(|| Rect::new_clamped(0, 0, 0, 0));
        {
            let mut inner = Ui::new(
                &mut layer,
                self.labels,
                self.palette,
                layer_origin,
                layer_clip,
                self.pointer,
                self.hits,
            );
            inner.menu_rows(inner_card, &heights, entries, highlight, (scroll, dimmed));
        }
        draw::blit(self.pixmap, &layer, shown.x(), shown.y());
        self.scrollbar(card, scroll, content);
    }

    fn menu_rows(
        &mut self,
        card: Rect,
        heights: &[i32],
        entries: &[MenuEntry<'_, A>],
        highlight: Option<usize>,
        (scroll, dimmed): (i32, &[usize]),
    ) {
        let palette = self.palette;
        let (icon_at, lead) = menu_leads(entries);
        let mut above = 0;
        for (index, (entry, &height)) in entries.iter().zip(heights).enumerate() {
            let row = Rect::new_clamped(
                card.x() + MENU_PADDING,
                card.y() + MENU_PADDING + above - scroll,
                card.width() - 2 * MENU_PADDING,
                height,
            );
            above += height;
            if row.bottom() <= card.y() || row.y() >= card.bottom() {
                continue;
            }
            let center_y = row.y() + row.height() / 2;
            match entry {
                MenuEntry::Item(item) => {
                    let dim = dimmed.contains(&index);
                    if !dim {
                        self.hit(row, item.action);
                    }
                    if highlight == Some(index) && !dim {
                        let fill = if item.danger {
                            with_alpha(palette.close, 30)
                        } else {
                            palette.hover
                        };
                        self.fill(row, to_f32(CONTROL_RADIUS), fill);
                    }
                    // A dimmed line's marks fade with its label.
                    let faded = |color| {
                        if dim {
                            with_alpha(color, DIMMED_ALPHA)
                        } else {
                            color
                        }
                    };
                    let chevron = if item.submenu {
                        let x = row.right() - MENU_LEAD - 3;
                        let color = faded(palette.text_muted);
                        self.chevron((to_f32(x), to_f32(center_y)), 10.0, color);
                        MENU_CHEVRON
                    } else {
                        0
                    };
                    let shortcut = item.shortcut.map_or(0, |shortcut| {
                        let width = self.text_width(shortcut, CAPTION);
                        let at = (row.right() - MENU_LEAD - chevron - width, center_y);
                        let color = faded(palette.text_muted);
                        self.label_centered(shortcut, at, CAPTION, color, width);
                        MENU_SHORTCUT_GAP + width
                    });
                    let color = match (dim, item.danger) {
                        (true, _) => with_alpha(palette.text_muted, DIMMED_ALPHA),
                        (false, true) => palette.close,
                        (false, false) => palette.text,
                    };
                    if let Some(icon) = item.icon {
                        let at = (row.x() + icon_at, center_y - MENU_ICON / 2);
                        let square = Rect::new_clamped(at.0, at.1, MENU_ICON, MENU_ICON);
                        let opacity = if dim {
                            f32::from(DIMMED_ALPHA) / 255.0
                        } else {
                            1.0
                        };
                        self.app_icon_faded(icon, square, opacity);
                    }
                    let room = row.width() - lead - MENU_LEAD - chevron - shortcut;
                    self.label_centered(item.label, (row.x() + lead, center_y), BODY, color, room);
                    if item.checked == Some(true) {
                        let check = (to_f32(row.x() + 15), to_f32(center_y));
                        self.check(check, 11.0, faded(palette.accent));
                    }
                }
                MenuEntry::Caption(text) => {
                    let room = row.width() - 2 * MENU_LEAD;
                    let at = (row.x() + MENU_LEAD, center_y);
                    self.label_centered(text, at, CAPTION, palette.text_muted, room);
                }
                MenuEntry::Divider => self.divider(row.x() + 6, row.y() + 4, row.width() - 12),
            }
        }
    }

    /// A menu's raised card: a soft shadow under it, concentric with it,
    /// and a hairline edge.
    fn menu_card(&mut self, card: Rect) {
        let palette = self.palette;
        let (layer, contact) = if palette.dark { (12, 40) } else { (5, 18) };
        for offset in [12, 10, 8, 6, 4, 2] {
            let shadow = card.outset(offset).translate(0, offset / 2);
            let radius = to_f32(CARD_RADIUS + offset);
            self.fill(shadow, radius, ColorU8::from_rgba(0, 0, 0, layer));
        }
        let radius = to_f32(CARD_RADIUS);
        self.fill(
            card.translate(0, 1),
            radius,
            ColorU8::from_rgba(0, 0, 0, contact),
        );
        self.card(card);
    }

    /// A tooltip of `text` for `anchor`, what it describes, placed by
    /// [`tooltip_rect`] inside `bounds`: one line on a small raised pill.
    /// Returns where it is.
    pub fn tooltip(&mut self, text: &str, anchor: Rect, bounds: Rect) -> Rect {
        let width = float_width(
            self.text_width(text, CAPTION),
            TOOLTIP_PADDING,
            TOOLTIP_MAX_WIDTH,
        );
        let rect = tooltip_rect(anchor, width, bounds);
        self.float_pill(rect, text, CAPTION, TOOLTIP_PADDING);
        rect
    }

    /// A raised pill floating over everything, as a menu's card does but
    /// lighter: a soft shadow within [`FLOAT_SHADOW_EXTENT`], the card's
    /// color and a hairline edge, with `text` in `style` centered on one
    /// line, `padding` clear of either end.
    fn float_pill(&mut self, rect: Rect, text: &str, style: TextStyle, padding: i32) {
        let palette = self.palette;
        let (layer, contact) = if palette.dark { (20, 40) } else { (9, 18) };
        for offset in [4, 2] {
            let shadow = rect.outset(offset).translate(0, offset / 2);
            let radius = to_f32(PILL_RADIUS + offset);
            self.fill(shadow, radius, ColorU8::from_rgba(0, 0, 0, layer));
        }
        let radius = to_f32(PILL_RADIUS);
        self.fill(
            rect.translate(0, 1),
            radius,
            ColorU8::from_rgba(0, 0, 0, contact),
        );
        self.fill(rect, radius, palette.card);
        self.outline(rect, radius, palette.border);
        let inner = Rect::new_clamped(
            rect.x() + padding,
            rect.y(),
            rect.width() - 2 * padding,
            rect.height(),
        );
        self.label_in(text, inner, style, palette.text, true);
    }

    /// A thin scrollbar along `area`'s right edge, when `content` is
    /// taller than `area` and scrolled down by `scroll`.
    pub fn scrollbar(&mut self, area: Rect, scroll: i32, content: i32) {
        let max = content - area.height();
        if max <= 0 {
            return;
        }
        let track = area.height() - 12;
        if track <= 0 {
            return;
        }
        let thumb = (track * area.height() / content).max(24).min(track);
        let y = area.y() + 6 + (track - thumb) * scroll.clamp(0, max) / max;
        let bar = Rect::new_clamped(area.right() - 6, y, 3, thumb);
        let color = with_alpha(self.palette.text, 64);
        self.fill(bar, 1.5, color);
    }
}

/// Whether any of a menu's `entries` is a setting, shown with a check mark.
/// Where a menu's items' icons start, and their labels: after the check
/// marks' room when any item has one, and after an icon's when any has one.
fn menu_leads<A>(entries: &[MenuEntry<'_, A>]) -> (i32, i32) {
    let icon_at = if menu_checks(entries) {
        MENU_CHECK_LEAD
    } else {
        MENU_LEAD
    };
    let icons = entries
        .iter()
        .any(|entry| matches!(entry, MenuEntry::Item(MenuItem { icon: Some(_), .. })));
    let lead = if icons {
        icon_at + MENU_ICON + MENU_ICON_GAP
    } else {
        icon_at
    };
    (icon_at, lead)
}

fn menu_checks<A>(entries: &[MenuEntry<'_, A>]) -> bool {
    entries.iter().any(|entry| {
        matches!(
            entry,
            MenuEntry::Item(MenuItem {
                checked: Some(_),
                ..
            })
        )
    })
}

/// Where a popup `size` long starting at `start` along an axis starts
/// once kept inside `low..high` less [`MENU_MARGIN`], the near edge
/// winning when it doesn't fit.
const fn keep_inside(start: i32, size: i32, (low, high): (i32, i32)) -> i32 {
    let far = high - MENU_MARGIN - size;
    let start = if start < far { start } else { far };
    if start > low + MENU_MARGIN {
        start
    } else {
        low + MENU_MARGIN
    }
}

/// Where a popup `size` long starts along an axis from `at`, within
/// `bounds` less a margin: flipped to end at `at` when it would cross the
/// far edge, then kept inside, the near edge winning.
fn place(at: i32, size: i32, (low, high): (i32, i32)) -> i32 {
    let start = if at + size > high - MENU_MARGIN {
        at - size
    } else {
        at
    };
    keep_inside(start, size, (low, high))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::{ShellStyle, TextRenderer};

    /// A tooltip sits centered under what it describes, over it when there
    /// is no room below, and always inside the bounds less their margin; a
    /// narrower one lies within the widest, which damage can count on.
    #[test]
    fn a_tooltip_sits_by_what_it_describes_inside_the_bounds() {
        let bounds = Rect::new_clamped(0, 0, 800, 600);
        let inside = |rect: Rect| {
            rect.x() >= MENU_MARGIN
                && rect.y() >= MENU_MARGIN
                && rect.right() <= bounds.right() - MENU_MARGIN
                && rect.bottom() <= bounds.bottom() - MENU_MARGIN
        };
        let anchor = Rect::new_clamped(300, 100, 28, 28);
        let tip = tooltip_rect(anchor, 120, bounds);
        assert_eq!(tip.y(), anchor.bottom() + TOOLTIP_GAP, "under it");
        assert_eq!(tip.x() + tip.width() / 2, anchor.x() + anchor.width() / 2);

        // On a taskbar at the foot, it rises over it.
        let pill = Rect::new_clamped(300, 556, 120, 36);
        let tip = tooltip_rect(pill, 120, bounds);
        assert_eq!(tip.bottom(), pill.y() - TOOLTIP_GAP);

        // At the corners and too wide for the bounds, it stays inside.
        for anchor in [
            Rect::new_clamped(-20, -20, 28, 28),
            Rect::new_clamped(790, 580, 28, 28),
            Rect::new_clamped(780, 10, 28, 28),
        ] {
            let widest = tooltip_rect(
                anchor,
                float_width(2000, TOOLTIP_PADDING, TOOLTIP_MAX_WIDTH),
                bounds,
            );
            assert!(inside(widest), "{anchor:?}: {widest:?}");
            assert!(inside(tooltip_rect(anchor, 2000, bounds)), "{anchor:?}");
            let tip = tooltip_rect(
                anchor,
                float_width(20, TOOLTIP_PADDING, TOOLTIP_MAX_WIDTH),
                bounds,
            );
            assert_eq!(tip.intersect(widest), Some(tip), "{anchor:?}");
        }
        assert_eq!(
            float_width(2000, TOOLTIP_PADDING, TOOLTIP_MAX_WIDTH),
            TOOLTIP_MAX_WIDTH
        );
    }

    /// A toast sits centered at the foot of its area, inside it.
    #[test]
    fn a_toast_sits_at_the_foot_of_its_area() {
        let area = Rect::new_clamped(0, 0, 1280, 752);
        let toast = toast_rect(232, area);
        assert_eq!(toast.bottom(), area.bottom() - TOAST_MARGIN);
        assert_eq!(toast.x() + toast.width() / 2, area.width() / 2);
        let widest = toast_rect(TOAST_MAX_WIDTH, area);
        assert_eq!(toast.intersect(widest), Some(toast));
        let narrow = Rect::new_clamped(0, 0, 300, 400);
        let toast = toast_rect(TOAST_MAX_WIDTH, narrow);
        assert!(toast.x() >= TOAST_MARGIN && toast.right() <= 300 - TOAST_MARGIN);
    }

    /// A submenu opens beside its menu, overlapping its edge so the pointer
    /// crosses no gap, its first line level with the row that opened it;
    /// on the left when the right has no room; and inside the bounds.
    #[test]
    fn a_submenu_opens_beside_its_row_and_stays_inside_the_bounds() {
        let bounds = Rect::new_clamped(0, 0, 800, 600);
        let heights = [32, 32, MENU_DIVIDER, 32];
        let height = 2 * MENU_PADDING + heights.iter().sum::<i32>();
        let parent = Rect::new_clamped(100, 100, 200, 120);
        let trigger = Rect::new_clamped(104, 136, 192, 32);

        let card = submenu_card_rect(parent, trigger, bounds, 180, &heights);
        assert_eq!(card.x(), parent.right() - SUBMENU_OVERLAP);
        assert_eq!(card.y() + MENU_PADDING, trigger.y(), "level with the row");
        assert_eq!((card.width(), card.height()), (180, height));
        assert_eq!(
            menu_row_rect(card, &heights, 0).map(Rect::y),
            Some(trigger.y())
        );

        // Near the right edge it opens on the left, overlapping as much.
        let parent = Rect::new_clamped(560, 100, 200, 120);
        let trigger = Rect::new_clamped(564, 136, 192, 32);
        let card = submenu_card_rect(parent, trigger, bounds, 180, &heights);
        assert_eq!(card.right(), parent.x() + SUBMENU_OVERLAP);

        // Near the bottom it rises to stay inside; too wide for either side,
        // it is kept inside too.
        let low = Rect::new_clamped(104, 560, 192, 32);
        let card = submenu_card_rect(parent, low, bounds, 180, &heights);
        assert_eq!(card.bottom(), bounds.bottom() - MENU_MARGIN);
        let wide = submenu_card_rect(parent, trigger, bounds, 700, &heights);
        assert_eq!(wide.x(), bounds.x() + MENU_MARGIN);
        assert!(wide.right() <= bounds.right() - MENU_MARGIN);

        // Many rows never spill outside a short window: the card caps its
        // height so its content can scroll inside it.
        let short = Rect::new_clamped(0, 0, 800, 160);
        let many = [32; 12];
        let capped = submenu_card_rect(parent, trigger, short, 180, &many);
        assert_eq!(capped.y(), short.y() + MENU_MARGIN);
        assert_eq!(capped.bottom(), short.bottom() - MENU_MARGIN);
        assert!(capped.height() < menu_content_height(&many));

        // Drawing a scrolled submenu clips click targets to the card and
        // reveals the bottom item once scrolled down.
        let mut pixmap = Pixmap::new(300, 160).expect("pixmap");
        let mut labels = LabelCache::new(TextRenderer::bitmap());
        let entries: Vec<MenuEntry<'_, usize>> = (0..12)
            .map(|index| {
                MenuEntry::Item(MenuItem {
                    label: "App",
                    shortcut: None,
                    checked: None,
                    danger: false,
                    submenu: false,
                    icon: None,
                    action: index,
                })
            })
            .collect();
        let card = Rect::new_clamped(20, 8, 180, 144);
        let max_scroll = menu_content_height(&many) - card.height();
        let mut hits = Vec::new();
        {
            let mut ui = Ui::new(
                &mut pixmap,
                &mut labels,
                ShellStyle::default().palette,
                (0, 0),
                Rect::new_clamped(0, 0, 300, 160),
                None,
                &mut hits,
            );
            ui.menu_in_scrolled(card, &entries, Some(11), max_scroll);
        }
        assert!(
            hits.iter().any(|&(_, id)| id == 11),
            "bottom item reachable"
        );
        assert!(!hits.iter().any(|&(_, id)| id == 0), "top item clipped out");
        for &(target, _) in &hits {
            assert!(
                target.y() >= card.y() + MENU_PADDING
                    && target.bottom() <= card.bottom() - MENU_PADDING,
                "{target:?} escaped {card:?}"
            );
        }
    }

    /// A button held down looks pressed while the pointer is on it, and
    /// only hovered once it slides off and back over another.
    #[test]
    fn a_held_button_looks_pressed_only_while_the_pointer_is_on_it() {
        let rect = Rect::new_clamped(10, 10, 80, 28);
        let draw = |pointer: (i32, i32), pressed: Option<u8>| {
            let mut pixmap = Pixmap::new(100, 48).expect("pixmap");
            let mut labels = LabelCache::new(TextRenderer::bitmap());
            let mut hits = Vec::new();
            let palette = ShellStyle::default().palette;
            let window = Rect::new_clamped(0, 0, 100, 48);
            Ui::new(
                &mut pixmap,
                &mut labels,
                palette,
                (0, 0),
                window,
                Some(pointer),
                &mut hits,
            )
            .with_pressed(pressed)
            .button(rect, "", 1);
            pixmap.pixel(14, 24).expect("pixel")
        };
        let (on, off) = ((50, 24), (95, 45));
        let resting = draw(off, None);
        let hovered = draw(on, None);
        let pressed = draw(on, Some(1));
        assert_ne!(hovered, resting);
        assert_ne!(pressed, hovered, "pressed is darker than hovered");
        assert_eq!(draw(off, Some(1)), resting, "slid off, it looks let go");
        assert_eq!(draw(on, Some(2)), hovered, "another held");
    }

    /// The thumb slides between two options through the space between
    /// them, and rests on one.
    #[test]
    fn a_segmented_thumb_slides_between_options() {
        let segments = [
            Some(Rect::new_clamped(0, 0, 40, 20)),
            Some(Rect::new_clamped(40, 0, 60, 20)),
        ];
        assert_eq!(thumb_rect(&segments, 0.0), segments[0]);
        assert_eq!(thumb_rect(&segments, 1.0), segments[1]);
        assert_eq!(
            thumb_rect(&segments, 0.5),
            Some(Rect::new_clamped(20, 0, 50, 20))
        );
        assert_eq!(thumb_rect(&segments, 7.0), segments[1], "kept to the last");
        assert_eq!(thumb_rect(&[], 0.0), None);
    }

    #[test]
    fn a_segmented_control_stays_inside_a_narrow_rect() {
        let mut pixmap = Pixmap::new(240, 48).expect("pixmap");
        let mut labels = LabelCache::new(TextRenderer::bitmap());
        let mut hits = Vec::new();
        let window = Rect::new_clamped(0, 0, 240, 48);
        let rect = Rect::new_clamped(20, 10, 160, CONTROL_HEIGHT);
        let options = ["Sharp", "Subtle", "Rounded", "Soft"];
        {
            let palette = ShellStyle::default().palette;
            let mut ui = Ui::new(
                &mut pixmap,
                &mut labels,
                palette,
                (0, 0),
                window,
                Some((100, 20)),
                &mut hits,
            );
            assert!(
                ui.segmented_width(&options, &[]) > rect.width(),
                "too narrow"
            );
            ui.segmented(rect, &options, &[], 2.0, |index| index);
        }
        let targets: Vec<usize> = hits.iter().map(|&(_, index)| index).collect();
        assert_eq!(targets, [0, 1, 2, 3], "every option can be clicked");
        for (target, _) in &hits {
            assert!(
                target.x() >= rect.x() && target.right() <= rect.right(),
                "{target:?} is outside {rect:?}"
            );
        }
        for (index, pixel) in pixmap.pixels().iter().enumerate() {
            let (x, y) = (index % 240, index / 240);
            let (x, y) = (i32::try_from(x).expect("x"), i32::try_from(y).expect("y"));
            if !rect.contains(x, y) {
                assert_eq!(pixel.alpha(), 0, "painted outside the control at {x}, {y}");
            }
        }
    }
}
