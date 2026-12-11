//! Text shown in a monospaced grid with line numbers: the Text Editor's
//! editable page and Quick Look's read-only one. It scrolls smoothly,
//! selects with the pointer and the keyboard, finds text with `Ctrl+F`,
//! copies and, when editable, cuts, pastes, types and undoes. Its caret
//! never blinks, so a still window draws nothing.

mod buffer;

use std::collections::VecDeque;
use std::ops::Range;
use std::path::Path;
use std::time::Instant;

use thiserror::Error;
use tiny_skia::{Color, Pixmap, Transform};

pub use buffer::{MAX_UNDO, TAB_WIDTH, TextBuffer, columns, find_all};

use super::draw::{self, CAPTION, LabelCache, rgb, with_alpha};
use super::icons::{Direction, Glyph};
use super::motion::SmoothScroll;
use super::read_file::read_regular;
use super::text_field::{TextField, typed_char};
use super::tokens::{CONTROL_RADIUS, DOUBLE_CLICK, DOUBLE_CLICK_SLOP};
use super::widgets::Ui;
use super::window::{Copied, PointerEvent, Request};
use crate::damage::Rect;
use crate::shell::{Palette, TextRenderer, TextStyle, to_f32, to_i32};
use crate::wayland::keys::{
    ALT, CONTROL, KEY_A, KEY_BACKSPACE, KEY_C, KEY_DELETE, KEY_DOWN, KEY_END, KEY_ENTER, KEY_ESC,
    KEY_F, KEY_HOME, KEY_KPENTER, KEY_LEFT, KEY_PAGEDOWN, KEY_PAGEUP, KEY_RIGHT, KEY_TAB, KEY_UP,
    KEY_X, KEY_Y, KEY_Z, SHIFT,
};

/// The text's style: set in a monospaced font.
const TEXT: TextStyle = TextStyle::new(13.0, 400);
/// A line's height, and the room above the first and below the last.
pub const LINE_HEIGHT: i32 = 20;
const PAD_Y: i32 = 8;
/// The room between the gutter's divider and the text, and around the
/// line numbers.
const PAD_X: i32 = 12;
const GUTTER_PAD: i32 = 12;
/// The find bar's height, its field's width and height, and its buttons'.
pub const FIND_BAR: i32 = 44;
const FIND_FIELD: (i32, i32) = (260, 28);
const FIND_BUTTON: i32 = 28;
/// The notice's strip at the foot, as when only part of a file shows.
const NOTICE_BAR: i32 = 28;
/// The caret's width.
const CARET: i32 = 2;
/// How many columns of a line are set as one label: a label has a
/// limit, and a long line's columns out of view are never set.
const CHUNK: usize = 64;
/// The text the font's column is measured on.
const SAMPLE: &str = "0000000000000000000000000000000000000000000000000000000000000000";
/// A match of what is found, and the one found last.
const MATCH: (u8, u8, u8) = (0xF5, 0x9E, 0x0B);

/// Why a file's text couldn't be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TextError {
    /// The file couldn't be opened or read, or isn't a regular file.
    #[error("This file couldn't be read.")]
    Unreadable,
    /// It holds a NUL byte: it isn't text.
    #[error("This file isn't text.")]
    Binary,
    /// It is larger than may be opened.
    #[error("This file is too large to open.")]
    TooLarge,
    /// Its bytes aren't UTF-8, so saving it would change them.
    #[error("This file isn't UTF-8 text.")]
    NotUtf8,
}

/// A file's text, as read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    /// The text: all of it, or its first part.
    pub text: String,
    /// Whether the file holds more than was read.
    pub truncated: bool,
}

/// Reads the text of the file at `path`, a regular file reached through no
/// link: at most `max` bytes, or only the first `max` when `partial`, and
/// then invalid UTF-8 shows as replacement characters, as only a reader
/// sees it.
///
/// # Errors
///
/// When it can't be read, holds a NUL byte, is larger than `max` and not
/// `partial`, or isn't UTF-8 and not `partial`.
pub fn load(path: &Path, max: u64, partial: bool) -> Result<Loaded, TextError> {
    let read = read_regular(path, max).map_err(|_| TextError::Unreadable)?;
    if read.truncated && !partial {
        return Err(TextError::TooLarge);
    }
    if read.bytes.contains(&0) {
        return Err(TextError::Binary);
    }
    let text = match String::from_utf8(read.bytes) {
        Ok(text) => text,
        Err(error) => {
            let utf8 = error.utf8_error();
            let mut bytes = error.into_bytes();
            // A character cut by the limit is left out whole.
            if read.truncated && utf8.error_len().is_none() {
                bytes.truncate(utf8.valid_up_to());
                String::from_utf8(bytes).map_err(|_| TextError::NotUtf8)?
            } else if partial {
                String::from_utf8_lossy(&bytes).into_owned()
            } else {
                return Err(TextError::NotUtf8);
            }
        }
    };
    Ok(Loaded {
        text,
        truncated: read.truncated,
    })
}

/// What a text view's own controls do, clicked: the app's own actions
/// carry them, and give them back to [`TextView::act`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextAction {
    /// The find field: it takes the keyboard.
    FindField,
    /// Finds the match before.
    FindPrevious,
    /// Finds the next match.
    FindNext,
    /// Closes the find bar.
    CloseFind,
}

/// The find bar: what is looked for, where it is found, and whether it
/// has the keyboard.
#[derive(Debug)]
struct Find {
    field: TextField,
    matches: Vec<Range<usize>>,
    current: Option<usize>,
    focused: bool,
}

/// A page of text in a monospaced grid.
#[derive(Debug)]
pub struct TextView {
    buffer: TextBuffer,
    /// A note at the foot, such as that only part of the file shows.
    notice: Option<String>,
    /// The monospaced labels, made when first drawn.
    labels: Option<LabelCache>,
    /// A column's width.
    advance: f32,
    scroll: SmoothScroll,
    scroll_x: i32,
    /// How far it can scroll each way, as last drawn.
    max_scroll: (i32, i32),
    /// Where the text was last drawn, and its gutter's width.
    area: Rect,
    gutter: i32,
    find: Option<Find>,
    /// Whether the window has the keyboard, so the caret shows.
    focused: bool,
    /// The modifiers held, as a scroll with `Shift` needs.
    modifiers: u32,
    /// Whether a drag selects.
    selecting: bool,
    last_click: Option<(Instant, (i32, i32))>,
    /// Whether to scroll the caret into view when next drawn.
    reveal: bool,
    /// The text's changes when matches were last found.
    searched: u64,
    requests: VecDeque<Request>,
    layer: Option<Pixmap>,
}

impl TextView {
    /// Shows `text`, editable or only to read, its caret at the start.
    #[must_use]
    pub fn new(text: String, editable: bool) -> Self {
        Self {
            buffer: TextBuffer::new(text, editable),
            notice: None,
            labels: None,
            advance: 8.0,
            scroll: SmoothScroll::default(),
            scroll_x: 0,
            max_scroll: (0, 0),
            area: Rect::new_clamped(0, 0, 1, 1),
            gutter: 0,
            find: None,
            focused: true,
            modifiers: 0,
            selecting: false,
            last_click: None,
            reveal: false,
            searched: 0,
            requests: VecDeque::new(),
            layer: None,
        }
    }

    /// The same view with `notice` at its foot.
    #[must_use]
    pub fn with_notice(mut self, notice: impl Into<String>) -> Self {
        self.notice = Some(notice.into());
        self
    }

    /// The text, caret and history.
    #[must_use]
    pub const fn buffer(&self) -> &TextBuffer {
        &self.buffer
    }

    /// Notes that the text as it is now was saved.
    pub fn mark_saved(&mut self) {
        self.buffer.mark_saved();
    }

    /// The window gained or lost the keyboard.
    pub const fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        if !focused {
            self.selecting = false;
        }
    }

    /// The keyboard's modifiers are now `modifiers`.
    pub const fn set_modifiers(&mut self, modifiers: u32) {
        self.modifiers = modifiers;
    }

    /// Whether the find bar is open.
    #[must_use]
    pub const fn is_finding(&self) -> bool {
        self.find.is_some()
    }

    /// Whether the find field has the keyboard.
    #[must_use]
    pub fn find_focused(&self) -> bool {
        self.find.as_ref().is_some_and(|find| find.focused)
    }

    /// What the find bar found: "3 of 12", or "No results"; none while
    /// nothing is looked for.
    #[must_use]
    pub fn find_status(&self) -> Option<String> {
        let find = self.find.as_ref()?;
        if find.field.text().is_empty() {
            return None;
        }
        Some(match find.current {
            Some(current) => format!("{} of {}", current + 1, find.matches.len()),
            None => "No results".to_owned(),
        })
    }

    /// Opens the find bar, or gives it the keyboard, with the selection
    /// on one line as what to find.
    pub fn open_find(&mut self) {
        let selected = self.buffer.selected();
        let query = (!selected.is_empty() && !selected.contains('\n')).then(|| selected.to_owned());
        let find = self.find.get_or_insert_with(|| Find {
            field: TextField::default(),
            matches: Vec::new(),
            current: None,
            focused: true,
        });
        find.focused = true;
        if let Some(query) = query {
            find.field = TextField::new("");
            find.field.insert(&query);
        }
        find.field.select_all();
        self.search(true);
    }

    /// Closes the find bar, leaving the match found selected.
    pub fn close_find(&mut self) {
        self.find = None;
    }

    /// Runs `action`, one of the view's own controls clicked at `at`.
    /// Returns whether it must be drawn again.
    pub fn act(&mut self, action: TextAction, at: (i32, i32)) -> bool {
        match action {
            TextAction::FindField => {
                if let Some(find) = &mut self.find {
                    find.focused = true;
                    find.field.click_at(at.0);
                }
            }
            TextAction::FindPrevious => self.step_match(false),
            TextAction::FindNext => self.step_match(true),
            TextAction::CloseFind => self.close_find(),
        }
        true
    }

    /// A key with `modifiers` held. The find field takes keys while it
    /// has the keyboard. Arrows, `Home`, `End` and the page keys move the
    /// caret, with `Shift` selecting and `Ctrl` by words or to the ends;
    /// `Ctrl+A` selects all, `Ctrl+C` copies and `Escape` closes the find
    /// bar. Editable, `Ctrl+X` cuts, `Ctrl+Z` undoes, `Ctrl+Shift+Z` and
    /// `Ctrl+Y` redo, and the rest type. Returns whether it took the key.
    pub fn on_key(&mut self, key: u32, modifiers: u32) -> bool {
        let (ctrl, shift, alt) = (
            modifiers & CONTROL != 0,
            modifiers & SHIFT != 0,
            modifiers & ALT != 0,
        );
        if ctrl && !alt && key == KEY_F {
            self.open_find();
            return true;
        }
        if let Some(find) = self.find.as_mut().filter(|find| find.focused) {
            match key {
                KEY_ESC => self.close_find(),
                KEY_ENTER | KEY_KPENTER => self.step_match(!shift),
                _ => {
                    let query = find.field.text().to_owned();
                    if !find.field.edit(key, modifiers) {
                        return false;
                    }
                    if find.field.text() != query {
                        self.search(true);
                    }
                }
            }
            return true;
        }
        if key == KEY_ESC && self.find.is_some() {
            self.close_find();
            return true;
        }
        if alt {
            return false;
        }
        let editable = self.buffer.editable();
        let page = isize::try_from((self.area.height() / LINE_HEIGHT - 1).max(1)).unwrap_or(1);
        match key {
            KEY_LEFT | KEY_RIGHT => self.buffer.step(key == KEY_RIGHT, ctrl, shift),
            KEY_UP | KEY_DOWN => self
                .buffer
                .move_lines(if key == KEY_UP { -1 } else { 1 }, shift),
            KEY_PAGEUP | KEY_PAGEDOWN => {
                self.buffer
                    .move_lines(if key == KEY_PAGEUP { -page } else { page }, shift);
            }
            KEY_HOME if ctrl => self.buffer.move_to(0, shift),
            KEY_END if ctrl => self.buffer.move_to(self.buffer.text().len(), shift),
            KEY_HOME | KEY_END => self.buffer.line_edge(key == KEY_END, shift),
            KEY_A if ctrl => self.buffer.select_all(),
            KEY_C if ctrl => self.copy(),
            KEY_X if ctrl && editable => {
                if !self.buffer.selection().is_empty() {
                    self.copy();
                    self.buffer.delete(false);
                }
            }
            KEY_Z if ctrl && editable => {
                if shift {
                    self.buffer.redo();
                } else {
                    self.buffer.undo();
                }
            }
            KEY_Y if ctrl && editable => {
                self.buffer.redo();
            }
            _ if ctrl || !editable => return false,
            KEY_ENTER | KEY_KPENTER => {
                self.buffer.insert("\n");
            }
            KEY_TAB => {
                self.buffer.insert("\t");
            }
            KEY_BACKSPACE => {
                self.buffer.delete(false);
            }
            KEY_DELETE => {
                self.buffer.delete(true);
            }
            _ => {
                let Some(typed) = typed_char(key, modifiers) else {
                    return false;
                };
                self.buffer.insert(typed.encode_utf8(&mut [0; 4]));
            }
        }
        self.search(false);
        self.reveal = true;
        true
    }

    /// Text pasted: into the find field while it has the keyboard, its
    /// first line, or else in place of the selection when editable.
    /// Returns whether anything changed.
    pub fn on_paste(&mut self, text: &str) -> bool {
        if let Some(find) = self.find.as_mut().filter(|find| find.focused) {
            let changed = find.field.insert(text.lines().next().unwrap_or_default());
            if changed {
                self.search(true);
            }
            return changed;
        }
        let changed = self.buffer.insert(text);
        if changed {
            self.search(false);
            self.reveal = true;
        }
        changed
    }

    /// A click places the caret, with `Shift` selecting to it; a double
    /// click selects a word, and a drag selects. Returns whether it must
    /// be drawn again.
    pub fn on_pointer(&mut self, event: PointerEvent) -> bool {
        match event {
            PointerEvent::Press { x, y, modifiers } => {
                if !self.area.contains(x, y) {
                    return false;
                }
                if let Some(find) = &mut self.find {
                    find.focused = false;
                }
                let offset = self.offset_at_point(x, y);
                let now = Instant::now();
                let double = self.last_click.is_some_and(|(at, from)| {
                    now.saturating_duration_since(at) <= DOUBLE_CLICK
                        && (from.0 - x).abs() <= DOUBLE_CLICK_SLOP
                        && (from.1 - y).abs() <= DOUBLE_CLICK_SLOP
                });
                if double {
                    self.buffer.select_word(offset);
                    self.last_click = None;
                    self.selecting = false;
                } else {
                    self.buffer.move_to(offset, modifiers & SHIFT != 0);
                    self.last_click = Some((now, (x, y)));
                    self.selecting = true;
                }
                true
            }
            PointerEvent::Motion { x, y } if self.selecting => {
                let offset = self.offset_at_point(x, y);
                self.buffer.move_to(offset, true);
                self.reveal = true;
                true
            }
            PointerEvent::Release { .. } | PointerEvent::Leave => {
                self.selecting = false;
                false
            }
            PointerEvent::Motion { .. } | PointerEvent::Menu { .. } => false,
        }
    }

    /// A scroll of `delta` pixels, across and down, at `x`, `y`: down the
    /// page gliding when `smooth`, and across it; a wheel that only turns
    /// down scrolls across with `Shift` held. Returns whether it must be
    /// drawn again.
    pub fn on_scroll(&mut self, x: i32, y: i32, (dx, dy): (f32, f32), smooth: bool) -> bool {
        if !self.area.contains(x, y) {
            return false;
        }
        let (dx, dy) = if dx == 0.0 && self.modifiers & SHIFT != 0 {
            (dy, 0.0)
        } else {
            (dx, dy)
        };
        let before = self.scroll_x;
        self.scroll_x = (self.scroll_x + to_i32(dx.round())).clamp(0, self.max_scroll.0);
        let across = self.scroll_x != before;
        if dy == 0.0 {
            return across;
        }
        let max = to_f32(self.max_scroll.1);
        let target = (self.scroll.target() + dy).clamp(0.0, max);
        self.scroll.scroll(target, Instant::now(), smooth) || across
    }

    /// The cursor at `at`: the text cursor over the text.
    #[must_use]
    pub fn cursor(&self, at: Option<(i32, i32)>) -> Option<&'static str> {
        at.filter(|&(x, y)| self.area.contains(x, y))
            .map(|_| "text")
    }

    /// Whether it is still scrolling.
    #[must_use]
    pub fn animating(&self) -> bool {
        self.scroll.is_active()
    }

    /// Ends a scroll where it is heading.
    pub fn finish_animations(&mut self) {
        self.scroll.jump_to(self.scroll.target());
    }

    /// What the view asks of its window: text to copy.
    pub fn take_request(&mut self) -> Option<Request> {
        self.requests.pop_front()
    }

    /// Puts the selection on the clipboard.
    fn copy(&mut self) {
        let selected = self.buffer.selected();
        if !selected.is_empty() {
            self.requests
                .push_back(Request::Copy(Copied::Text(selected.to_owned())));
        }
    }

    /// Finds what the find bar holds again, when it or the text changed.
    /// With `select`, as when what is looked for changed, the first match
    /// from the selection on is selected and scrolled to.
    fn search(&mut self, select: bool) {
        let changes = self.buffer.changes();
        let Some(find) = &mut self.find else {
            return;
        };
        if !select && changes == self.searched {
            return;
        }
        self.searched = changes;
        find.matches = find_all(self.buffer.text(), find.field.text());
        if select {
            let from = self.buffer.selection().start;
            find.current = find
                .matches
                .iter()
                .position(|found| found.start >= from)
                .or_else(|| (!find.matches.is_empty()).then_some(0));
            if let Some(found) = find.current.and_then(|current| find.matches.get(current)) {
                self.buffer.select(found.clone());
                self.reveal = true;
            }
        } else {
            find.current = find
                .current
                .filter(|_| !find.matches.is_empty())
                .map(|current| current.min(find.matches.len() - 1));
        }
    }

    /// Selects the next match, or the one before, round from the ends.
    fn step_match(&mut self, forward: bool) {
        self.search(false);
        let Some(find) = &mut self.find else {
            return;
        };
        let count = find.matches.len();
        if count == 0 {
            return;
        }
        let caret = self.buffer.caret();
        let next = match (find.current, forward) {
            (Some(current), true) => (current + 1) % count,
            (Some(current), false) => (current + count - 1) % count,
            (None, true) => find
                .matches
                .iter()
                .position(|found| found.start >= caret)
                .unwrap_or(0),
            (None, false) => find
                .matches
                .iter()
                .rposition(|found| found.end <= caret)
                .unwrap_or(count - 1),
        };
        find.current = Some(next);
        if let Some(found) = find.matches.get(next) {
            self.buffer.select(found.clone());
            self.reveal = true;
        }
    }

    /// The character boundary nearest window point `x`, `y`.
    fn offset_at_point(&self, x: i32, y: i32) -> usize {
        let top = y - self.area.y() - PAD_Y + self.scroll.offset();
        let last = self.buffer.line_count() - 1;
        let line = usize::try_from(top.div_euclid(LINE_HEIGHT)).map_or(0, |line| line.min(last));
        let left = x - self.area.x() - self.gutter - PAD_X + self.scroll_x;
        let column = (to_f32(left) / self.advance).round().max(0.0);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a column is small and not negative"
        )]
        let column = column as usize;
        self.buffer.offset_at(line, column)
    }

    /// The x of `column`, from the text's left edge, in the view's own
    /// pixels.
    fn column_x(&self, column: usize) -> i32 {
        #[expect(clippy::cast_precision_loss, reason = "columns are far below 2^24")]
        let x = column as f32 * self.advance;
        to_i32(x.round())
    }

    /// Draws the page in `rect`, with the find bar above it while open and
    /// its notice below; its controls are hit as `act` names them.
    pub fn render<A: Copy + PartialEq>(
        &mut self,
        ui: &mut Ui<'_, A>,
        rect: Rect,
        act: impl Fn(TextAction) -> A,
    ) {
        let scale = ui.scale();
        let labels = self
            .labels
            .get_or_insert_with(|| LabelCache::new(TextRenderer::monospace()));
        labels.set_scale(scale);
        #[expect(clippy::cast_precision_loss, reason = "a short sample")]
        let advance = to_f32(labels.cursor_x(SAMPLE, SAMPLE.len(), TEXT)) / SAMPLE.len() as f32;
        self.advance = advance.max(1.0);
        let mut area = rect;
        if self.find.is_some() {
            let bar = Rect::new_clamped(rect.x(), rect.y(), rect.width(), FIND_BAR);
            self.find_bar(ui, bar, &act);
            area = Rect::new_clamped(
                rect.x(),
                bar.bottom(),
                rect.width(),
                rect.height() - FIND_BAR,
            );
        }
        if let Some(notice) = &self.notice {
            let strip = Rect::new_clamped(
                area.x(),
                area.bottom() - NOTICE_BAR,
                area.width(),
                NOTICE_BAR,
            );
            ui.divider(strip.x(), strip.y(), strip.width());
            let palette = ui.palette;
            let room = Rect::new_clamped(
                strip.x() + PAD_X,
                strip.y(),
                strip.width() - 2 * PAD_X,
                strip.height(),
            );
            ui.label_in(notice, room, CAPTION, palette.text_muted, false);
            area = Rect::new_clamped(area.x(), area.y(), area.width(), area.height() - NOTICE_BAR);
        }
        self.area = area;
        let count = self.buffer.line_count();
        let digits = count.to_string().len().max(2);
        self.gutter = self.column_x(digits) + 2 * GUTTER_PAD;
        self.scroll_into_view();
        self.scroll.advance(Instant::now());
        self.draw_page(ui, area);
        let content = 2 * PAD_Y
            + i32::try_from(count)
                .unwrap_or(i32::MAX)
                .saturating_mul(LINE_HEIGHT);
        ui.scrollbar(area, self.scroll.offset(), content);
    }

    /// Keeps the scroll within the text and, when asked, the caret in
    /// view.
    fn scroll_into_view(&mut self) {
        let count = i32::try_from(self.buffer.line_count()).unwrap_or(i32::MAX);
        let content = 2 * PAD_Y + count.saturating_mul(LINE_HEIGHT);
        let height = self.area.height();
        self.max_scroll.1 = (content - height).max(0);
        self.scroll.clamp(to_f32(self.max_scroll.1));
        let text_width = self.area.width() - self.gutter - 2 * PAD_X;
        if !std::mem::take(&mut self.reveal) {
            return;
        }
        let (line, column) = self.buffer.position(self.buffer.caret());
        let top = PAD_Y
            + i32::try_from(line)
                .unwrap_or(i32::MAX)
                .saturating_mul(LINE_HEIGHT);
        let scroll = to_i32(self.scroll.target().round());
        if top - PAD_Y < scroll {
            self.scroll.jump_to(to_f32(top - PAD_Y));
        } else if top + LINE_HEIGHT + PAD_Y > scroll + height {
            self.scroll
                .jump_to(to_f32(top + LINE_HEIGHT + PAD_Y - height));
        }
        self.scroll.clamp(to_f32(self.max_scroll.1));
        let x = self.column_x(column);
        if x < self.scroll_x {
            self.scroll_x = x;
        } else if x + CARET > self.scroll_x + text_width {
            self.scroll_x = x + CARET - text_width;
        }
        self.scroll_x = self.scroll_x.max(0);
    }

    /// The find bar in `bar`: its field, what it found, and its buttons.
    fn find_bar<A: Copy + PartialEq>(
        &mut self,
        ui: &mut Ui<'_, A>,
        bar: Rect,
        act: &impl Fn(TextAction) -> A,
    ) {
        let palette = ui.palette;
        let status = self.find_status();
        let focused = self.focused;
        let Some(find) = &mut self.find else {
            return;
        };
        let top = bar.y() + (FIND_BAR - FIND_FIELD.1) / 2;
        let width = FIND_FIELD
            .0
            .min(bar.width() - 4 * FIND_BUTTON - 3 * PAD_X - 80)
            .max(80);
        let field = Rect::new_clamped(bar.x() + PAD_X, top, width, FIND_FIELD.1);
        ui.hit(field, act(TextAction::FindField));
        let active = focused && find.focused;
        ui.field(field, CONTROL_RADIUS, active);
        ui.glyph(
            Glyph::Search,
            (field.x() + 14, field.y() + field.height() / 2),
            palette.text_muted,
        );
        let inner = Rect::new_clamped(
            field.x() + 28,
            field.y(),
            field.width() - 36,
            field.height(),
        );
        ui.field_text(inner, &mut find.field, active, "Find");
        let found = !find.matches.is_empty();
        let mut x = field.right() + PAD_X;
        let button = |x: i32| Rect::new_clamped(x, top, FIND_BUTTON, FIND_BUTTON);
        let previous = found.then(|| act(TextAction::FindPrevious));
        ui.tool_button(button(x), Glyph::Chevron(Direction::Up), false, previous);
        x += FIND_BUTTON + 2;
        let next = found.then(|| act(TextAction::FindNext));
        ui.tool_button(button(x), Glyph::Chevron(Direction::Down), false, next);
        x += FIND_BUTTON + PAD_X;
        if let Some(status) = status {
            let color = if found {
                palette.text_muted
            } else {
                palette.close
            };
            let room = bar.right() - FIND_BUTTON - 2 * PAD_X - x;
            ui.label_centered(&status, (x, bar.y() + FIND_BAR / 2), CAPTION, color, room);
        }
        let close = button(bar.right() - PAD_X - FIND_BUTTON);
        ui.tool_button(close, Glyph::Close, false, Some(act(TextAction::CloseFind)));
        ui.divider(bar.x(), bar.bottom() - 1, bar.width());
    }

    /// The lines in view, in `area`: highlights, text, caret, and the
    /// gutter's numbers over it all.
    fn draw_page<A: Copy + PartialEq>(&mut self, ui: &mut Ui<'_, A>, area: Rect) {
        let palette = ui.palette;
        let scale = ui.scale();
        let shown = area.scale(scale);
        let side = |pixels: i32| u32::try_from(pixels).unwrap_or(1).max(1);
        let mut layer = self
            .layer
            .take()
            .filter(|layer| {
                (draw::pixmap_width(layer), draw::pixmap_height(layer))
                    == (shown.width(), shown.height())
            })
            .or_else(|| Pixmap::new(side(shown.width()), side(shown.height())));
        let Some(layer_pixmap) = layer.as_mut() else {
            return;
        };
        layer_pixmap.fill(Color::TRANSPARENT);
        let transform = Transform::from_scale(to_f32(scale), to_f32(scale));
        let (width, height) = (area.width(), area.height());
        let scroll = self.scroll.offset();
        let count = self.buffer.line_count();
        let last = usize::try_from((scroll + height) / LINE_HEIGHT + 1)
            .unwrap_or(0)
            .min(count.saturating_sub(1));
        let first = usize::try_from((scroll - PAD_Y).max(0) / LINE_HEIGHT)
            .unwrap_or(0)
            .min(last);
        let text_left = self.gutter + PAD_X - self.scroll_x;
        let line_top = |line: usize| {
            PAD_Y
                + i32::try_from(line)
                    .unwrap_or(i32::MAX)
                    .saturating_mul(LINE_HEIGHT)
                - scroll
        };
        let selection = self.buffer.selection();
        let caret_line = self.buffer.line_of(self.buffer.caret());
        let editable = self.buffer.editable();
        // The caret's line, faintly, while there is nothing selected.
        if editable && selection.is_empty() && (first..=last).contains(&caret_line) {
            let band = Rect::new_clamped(
                self.gutter,
                line_top(caret_line),
                width - self.gutter,
                LINE_HEIGHT,
            );
            draw::fill_rect(layer_pixmap, band, with_alpha(palette.text, 9), transform);
        }
        self.draw_highlights(
            layer_pixmap,
            (first, last),
            palette.accent,
            (text_left, transform),
            &line_top,
        );
        let advance = self.advance.max(1.0);
        let first_column = to_usize((to_f32(self.scroll_x.max(0)) / advance).floor());
        let last_column = to_usize((to_f32(self.scroll_x.max(0) + width) / advance).ceil()) + 1;
        let mut widest = 0;
        for line in first..=last {
            let text = self.buffer.line(line);
            widest = widest.max(columns(text));
            let y = line_top(line);
            for (column, chunk) in chunks(text, first_column, last_column) {
                let x = text_left + self.column_x(column);
                if let Some(labels) = &mut self.labels
                    && let Some(label) = labels.get(&chunk, TEXT, palette.text, i32::MAX)
                {
                    label.draw(layer_pixmap, x, y + (LINE_HEIGHT - label.height()) / 2);
                }
            }
        }
        self.max_scroll.0 =
            (self.column_x(widest) + CARET - (width - self.gutter - 2 * PAD_X)).max(0);
        if editable && self.focused && !self.find_focused() && (first..=last).contains(&caret_line)
        {
            let (_, column) = self.buffer.position(self.buffer.caret());
            let x = text_left + self.column_x(column) - CARET / 2;
            if x >= self.gutter {
                let caret = Rect::new_clamped(x, line_top(caret_line) + 2, CARET, LINE_HEIGHT - 4);
                draw::fill_rect(layer_pixmap, caret, palette.accent, transform);
            }
        }
        let current = editable.then_some(caret_line);
        let paint = (palette, transform);
        self.draw_gutter(
            layer_pixmap,
            (first, last),
            current,
            paint,
            height,
            &line_top,
        );
        draw::blit(ui.pixmap(), layer_pixmap, shown.x(), shown.y());
        self.layer = layer;
    }

    /// The matches found among `lines`, the one found last brighter, and
    /// the selection in `accent`.
    fn draw_highlights(
        &self,
        pixmap: &mut Pixmap,
        (first, last): (usize, usize),
        accent: tiny_skia::ColorU8,
        place: (i32, Transform),
        line_top: &impl Fn(usize) -> i32,
    ) {
        let visible = self.buffer.line_range(first).start..self.buffer.line_range(last).end;
        if let Some(find) = &self.find {
            let start = find
                .matches
                .partition_point(|found| found.end <= visible.start);
            for (index, found) in find.matches.iter().enumerate().skip(start) {
                if found.start > visible.end {
                    break;
                }
                let alpha = if find.current == Some(index) { 150 } else { 70 };
                let color = with_alpha(rgb(MATCH.0, MATCH.1, MATCH.2), alpha);
                self.highlight(pixmap, found.clone(), (first, last), color, place, line_top);
            }
        }
        let selection = self.buffer.selection();
        if !selection.is_empty() {
            let color = with_alpha(accent, 70);
            self.highlight(pixmap, selection, (first, last), color, place, line_top);
        }
    }

    /// The gutter, `height` tall, over any text scrolled under it: the
    /// numbers of `lines`, the `current` one stronger, and its divider.
    fn draw_gutter(
        &mut self,
        pixmap: &mut Pixmap,
        (first, last): (usize, usize),
        current: Option<usize>,
        (palette, transform): (Palette, Transform),
        height: i32,
        line_top: &impl Fn(usize) -> i32,
    ) {
        let gutter = Rect::new_clamped(0, 0, self.gutter, height);
        draw::fill_rect(pixmap, gutter, palette.sheet, transform);
        for line in first..=last {
            let number = (line + 1).to_string();
            let color = if current == Some(line) {
                palette.text
            } else {
                palette.text_muted
            };
            if let Some(labels) = &mut self.labels
                && let Some(label) = labels.get(&number, TEXT, color, i32::MAX)
            {
                let x = self.gutter - GUTTER_PAD - label.width();
                label.draw(
                    pixmap,
                    x,
                    line_top(line) + (LINE_HEIGHT - label.height()) / 2,
                );
            }
        }
        let divider = Rect::new_clamped(self.gutter - 1, 0, 1, height);
        draw::fill_rect(pixmap, divider, palette.border, transform);
    }

    /// Fills `range`'s part of each line in `lines` with `color`, a line
    /// break selected showing as half a column past the line's end.
    fn highlight(
        &self,
        pixmap: &mut Pixmap,
        range: Range<usize>,
        (first, last): (usize, usize),
        color: tiny_skia::ColorU8,
        (text_left, transform): (i32, Transform),
        line_top: &impl Fn(usize) -> i32,
    ) {
        let from = self.buffer.line_of(range.start).max(first);
        let to = self.buffer.line_of(range.end).min(last);
        for line in from..=to {
            let bytes = self.buffer.line_range(line);
            let start = range.start.max(bytes.start);
            let end = range.end.min(bytes.end);
            if start > end {
                continue;
            }
            let (_, start_column) = self.buffer.position(start);
            let (_, end_column) = self.buffer.position(end);
            let left = text_left + self.column_x(start_column);
            let mut right = text_left + self.column_x(end_column);
            if range.end > bytes.end {
                right += to_i32(self.advance / 2.0).max(2);
            }
            if right > left {
                let band = Rect::new_clamped(left, line_top(line), right - left, LINE_HEIGHT);
                draw::fill_rect(pixmap, band, color, transform);
            }
        }
    }
}

/// A column's width in whole pixels, at least one.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a column is a few pixels"
)]
fn to_usize(advance: f32) -> usize {
    (advance.round() as usize).max(1)
}

/// The columns `first..=last` of `line`, rounded out to whole chunks of
/// [`CHUNK`] columns, as `(first column, text)`: tabs as the spaces to
/// their stops, and other control characters as spaces.
fn chunks(line: &str, first: usize, last: usize) -> Vec<(usize, String)> {
    let (first_chunk, last_chunk) = (first / CHUNK, last / CHUNK);
    let mut chunks: Vec<(usize, String)> = Vec::new();
    let mut column = 0;
    let mut push = |column: usize, c: char| {
        let chunk = column / CHUNK;
        if chunk < first_chunk || chunk > last_chunk {
            return;
        }
        match chunks.last_mut() {
            Some((start, text)) if *start == chunk * CHUNK => text.push(c),
            _ => chunks.push((chunk * CHUNK, c.to_string())),
        }
    };
    for c in line.chars() {
        if column / CHUNK > last_chunk {
            break;
        }
        if c == '\t' {
            let stop = (column / TAB_WIDTH + 1) * TAB_WIDTH;
            for at in column..stop {
                push(at, ' ');
            }
            column = stop;
        } else {
            push(column, if c.is_control() { ' ' } else { c });
            column += 1;
        }
    }
    chunks.retain(|(_, text)| !text.trim().is_empty());
    chunks
}

#[cfg(test)]
mod tests;
