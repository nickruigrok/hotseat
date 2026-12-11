//! The text a [`super::TextView`] shows and edits: its lines, caret and
//! selection in byte offsets on character boundaries, columns as a
//! monospaced grid shows them, and a bounded history of edits to undo.

use std::ops::Range;

/// The columns a tab advances to the next multiple of.
pub const TAB_WIDTH: usize = 4;
/// The most edits kept to undo.
pub const MAX_UNDO: usize = 500;
/// The most text bytes retained across undo/redo history (32 MiB).
const MAX_UNDO_BYTES: usize = 32 * 1024 * 1024;

/// One change: `removed` at `at` replaced by `inserted`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Edit {
    /// Names the text as this edit left it, for telling it was saved.
    id: u64,
    at: usize,
    removed: String,
    inserted: String,
    /// The selection before it, as anchor and caret.
    before: (usize, usize),
    /// Whether it was typed a character at a time, so the next character
    /// typed after it joins it.
    typed: bool,
}

impl Edit {
    const fn bytes(&self) -> usize {
        self.removed.len().saturating_add(self.inserted.len())
    }
}

/// Text with a caret, a selection and a history of edits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextBuffer {
    text: String,
    caret: usize,
    /// Where the selection started: it runs from here to the caret.
    anchor: usize,
    /// Where each line starts; the first at 0.
    lines: Vec<usize>,
    /// The column moving up and down aims for, kept across short lines.
    goal: Option<usize>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    undo_bytes: usize,
    next_id: u64,
    /// The id of the text before the oldest edit kept.
    base_id: u64,
    /// The id of the text as last saved or opened.
    saved_id: u64,
    /// Counts every change to the text, undone ones too.
    changes: u64,
    editable: bool,
}

impl TextBuffer {
    /// `text`, the caret at its start, editable or only to read and
    /// select.
    #[must_use]
    pub fn new(text: String, editable: bool) -> Self {
        let lines = line_starts(&text);
        Self {
            text,
            caret: 0,
            anchor: 0,
            lines,
            goal: None,
            undo: Vec::new(),
            redo: Vec::new(),
            undo_bytes: 0,
            next_id: 1,
            base_id: 0,
            saved_id: 0,
            changes: 0,
            editable,
        }
    }

    /// The text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Whether it can be edited.
    #[must_use]
    pub const fn editable(&self) -> bool {
        self.editable
    }

    /// The caret, as a byte offset.
    #[must_use]
    pub const fn caret(&self) -> usize {
        self.caret
    }

    /// The selected bytes, empty when nothing is selected.
    #[must_use]
    pub fn selection(&self) -> Range<usize> {
        self.anchor.min(self.caret)..self.anchor.max(self.caret)
    }

    /// The selected text.
    #[must_use]
    pub fn selected(&self) -> &str {
        self.text.get(self.selection()).unwrap_or_default()
    }

    /// How many lines there are: one more than there are line breaks.
    #[must_use]
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// The bytes of line `index`, without its line break: a carriage
    /// return before it is the break's too.
    #[must_use]
    pub fn line_range(&self, index: usize) -> Range<usize> {
        let Some(&start) = self.lines.get(index) else {
            return self.text.len()..self.text.len();
        };
        let mut end = self
            .lines
            .get(index + 1)
            .map_or(self.text.len(), |next| next - 1);
        if end > start && self.text.as_bytes().get(end - 1) == Some(&b'\r') && end < self.text.len()
        {
            end -= 1;
        }
        start..end
    }

    /// Line `index`'s text.
    #[must_use]
    pub fn line(&self, index: usize) -> &str {
        self.text.get(self.line_range(index)).unwrap_or_default()
    }

    /// The line `offset` is on.
    #[must_use]
    pub fn line_of(&self, offset: usize) -> usize {
        self.lines
            .partition_point(|&start| start <= offset)
            .saturating_sub(1)
    }

    /// The line and column `offset` shows at, tabs reaching their stops.
    #[must_use]
    pub fn position(&self, offset: usize) -> (usize, usize) {
        let line = self.line_of(offset);
        let range = self.line_range(line);
        let end = offset.clamp(range.start, range.end);
        (
            line,
            columns(self.text.get(range.start..end).unwrap_or_default()),
        )
    }

    /// The character boundary on line `line` nearest column `column`.
    #[must_use]
    pub fn offset_at(&self, line: usize, column: usize) -> usize {
        let range = self.line_range(line.min(self.line_count().saturating_sub(1)));
        let mut at = 0;
        for (index, c) in self.text[range.clone()].char_indices() {
            let next = advance(at, c);
            if column < next {
                // From the middle of a wide tab on, the boundary after it.
                let after = column - at >= (next - at).div_ceil(2);
                return range.start + index + if after { c.len_utf8() } else { 0 };
            }
            at = next;
        }
        range.end
    }

    /// Selects `range`, its end the caret, kept within the text and on
    /// character boundaries.
    pub fn select(&mut self, range: Range<usize>) {
        self.anchor = self.text.floor_char_boundary(range.start);
        self.caret = self.text.floor_char_boundary(range.end);
        self.goal = None;
    }

    /// Selects the whole text.
    pub fn select_all(&mut self) {
        self.select(0..self.text.len());
    }

    /// Moves the caret to `offset`, extending the selection with
    /// `extend`.
    pub fn move_to(&mut self, offset: usize, extend: bool) {
        self.caret = self.text.floor_char_boundary(offset);
        if !extend {
            self.anchor = self.caret;
        }
        self.goal = None;
    }

    /// Selects the word, or the run of spaces or of other characters,
    /// around `offset`.
    pub fn select_word(&mut self, offset: usize) {
        let range = self.line_range(self.line_of(offset));
        let at = self
            .text
            .floor_char_boundary(offset)
            .clamp(range.start, range.end);
        let (head, tail) = (&self.text[range.start..at], &self.text[at..range.end]);
        let Some(kind) = tail
            .chars()
            .next()
            .or_else(|| head.chars().next_back())
            .map(class)
        else {
            return;
        };
        let run = |chars: &mut dyn Iterator<Item = char>| -> usize {
            chars
                .take_while(|&c| class(c) == kind)
                .map(char::len_utf8)
                .sum()
        };
        let start = at - run(&mut head.chars().rev());
        let end = at + run(&mut tail.chars());
        self.select(start..end);
    }

    /// Moves the caret a character left or right, or a word with `word`,
    /// extending the selection with `extend`; without it, a selection
    /// collapses to its edge.
    pub fn step(&mut self, right: bool, word: bool, extend: bool) {
        let selection = self.selection();
        let to = if !extend && !selection.is_empty() && !word {
            if right {
                selection.end
            } else {
                selection.start
            }
        } else if word {
            self.word_edge(self.caret, right)
        } else if right {
            self.after(self.caret)
        } else {
            self.before(self.caret)
        };
        self.move_to(to, extend);
    }

    /// Moves the caret `lines` lines up (negative) or down, keeping its
    /// column, extending the selection with `extend`. Past the first or
    /// last line it goes to the text's start or end.
    pub fn move_lines(&mut self, lines: isize, extend: bool) {
        let (line, column) = self.position(self.caret);
        let goal = self.goal.unwrap_or(column);
        let last = self.line_count() - 1;
        let target = line.checked_add_signed(lines);
        let to = match target {
            None => 0,
            Some(target) if target > last => self.text.len(),
            Some(target) => self.offset_at(target, goal),
        };
        self.move_to(to, extend);
        self.goal = Some(goal);
    }

    /// Moves the caret to its line's start or end, extending the
    /// selection with `extend`.
    pub fn line_edge(&mut self, end: bool, extend: bool) {
        let range = self.line_range(self.line_of(self.caret));
        self.move_to(if end { range.end } else { range.start }, extend);
    }

    /// Puts `text` in place of the selection, as typing or a paste does.
    /// Returns whether anything changed; nothing does when it isn't
    /// editable.
    pub fn insert(&mut self, text: &str) -> bool {
        let selection = self.selection();
        let typed = selection.is_empty() && text.chars().count() == 1 && text != "\n";
        self.replace(selection, text, typed)
    }

    /// Removes the selection or, when nothing is selected, the character
    /// before the caret, or after it with `forward`.
    pub fn delete(&mut self, forward: bool) -> bool {
        let mut selection = self.selection();
        if selection.is_empty() {
            selection = if forward {
                self.caret..self.after(self.caret)
            } else {
                self.before(self.caret)..self.caret
            };
        }
        !selection.is_empty() && self.replace(selection, "", false)
    }

    /// Undoes the last edit; returns whether there was one.
    pub fn undo(&mut self) -> bool {
        let Some(edit) = self.undo.pop() else {
            return false;
        };
        let range = edit.at..edit.at + edit.inserted.len();
        self.splice(range, &edit.removed);
        self.anchor = edit.before.0;
        self.caret = edit.before.1;
        self.goal = None;
        self.redo.push(edit);
        true
    }

    /// Does the last edit undone again; returns whether there was one.
    pub fn redo(&mut self) -> bool {
        let Some(edit) = self.redo.pop() else {
            return false;
        };
        let range = edit.at..edit.at + edit.removed.len();
        self.splice(range, &edit.inserted);
        let caret = edit.at + edit.inserted.len();
        self.select(caret..caret);
        self.undo.push(edit);
        true
    }

    /// Whether the text differs from when it was last saved or opened.
    #[must_use]
    pub fn dirty(&self) -> bool {
        self.current_id() != self.saved_id
    }

    /// Notes that the text as it is now was saved.
    pub fn mark_saved(&mut self) {
        self.saved_id = self.current_id();
    }

    /// How many times the text changed, so a view can tell it did.
    #[must_use]
    pub const fn changes(&self) -> u64 {
        self.changes
    }

    fn current_id(&self) -> u64 {
        self.undo.last().map_or(self.base_id, |edit| edit.id)
    }

    /// Replaces `range` with `text`, recording it to undo: a character
    /// `typed` right after the last one typed joins its edit, until a
    /// space starts a new word or the text was saved in between.
    fn replace(&mut self, range: Range<usize>, text: &str, typed: bool) -> bool {
        if !self.editable || (range.is_empty() && text.is_empty()) {
            return false;
        }
        let before = (self.anchor, self.caret);
        let removed = self.text[range.clone()].to_owned();
        self.splice(range.clone(), text);
        let caret = range.start + text.len();
        self.select(caret..caret);
        for dropped in self.redo.drain(..) {
            self.undo_bytes = self.undo_bytes.saturating_sub(dropped.bytes());
        }
        let saved = self.saved_id;
        let can_merge = self.undo.last().is_some_and(|last| {
            let starts_word = text.starts_with(char::is_whitespace)
                && !last.inserted.ends_with(char::is_whitespace);
            typed
                && last.typed
                && last.id != saved
                && last.at + last.inserted.len() == range.start
                && !starts_word
                && self.undo_bytes.saturating_add(text.len()) <= MAX_UNDO_BYTES
        });
        if can_merge && let Some(last) = self.undo.last_mut() {
            last.inserted.push_str(text);
            self.undo_bytes = self.undo_bytes.saturating_add(text.len());
            return true;
        }
        let id = self.next_id;
        self.next_id += 1;
        let edit = Edit {
            id,
            at: range.start,
            removed,
            inserted: text.to_owned(),
            before,
            typed,
        };
        let cost = edit.bytes();
        if cost > MAX_UNDO_BYTES {
            self.undo.clear();
            self.undo_bytes = 0;
            self.base_id = id;
            return true;
        }
        self.undo.push(edit);
        self.undo_bytes = self.undo_bytes.saturating_add(cost);
        while self.undo.len() > MAX_UNDO || self.undo_bytes > MAX_UNDO_BYTES {
            let oldest = self.undo.remove(0);
            self.undo_bytes = self.undo_bytes.saturating_sub(oldest.bytes());
            self.base_id = oldest.id;
        }
        true
    }

    /// Replaces `range` with `text` and updates the lines' starts.
    fn splice(&mut self, range: Range<usize>, text: &str) {
        self.text.replace_range(range.clone(), text);
        self.changes += 1;
        let first = self.lines.partition_point(|&start| start <= range.start);
        let last = self.lines.partition_point(|&start| start <= range.end);
        let added: Vec<usize> = text
            .match_indices('\n')
            .map(|(index, _)| range.start + index + 1)
            .collect();
        let count = added.len();
        self.lines.splice(first..last, added);
        for start in &mut self.lines[first + count..] {
            *start = *start - range.len() + text.len();
        }
    }

    /// The character boundary before `at`, treating `\r\n` as one break.
    fn before(&self, at: usize) -> usize {
        let prev = self.text[..at]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index);
        if self.text[prev..at] == *"\n" && self.text[..prev].ends_with('\r') {
            prev - 1
        } else {
            prev
        }
    }

    /// The character boundary after `at`, treating `\r\n` as one break.
    fn after(&self, at: usize) -> usize {
        if self.text[at..].starts_with("\r\n") {
            return at + 2;
        }
        self.text[at..]
            .chars()
            .next()
            .map_or(at, |next| at + next.len_utf8())
    }

    /// Where the word before or after `at` ends, past any spaces first;
    /// a line break (`\n` or `\r\n`) is a stop of its own.
    fn word_edge(&self, at: usize, right: bool) -> usize {
        if right {
            if self.text[at..].starts_with("\r\n") {
                return at + 2;
            }
            at + word_span(self.text[at..].chars())
        } else {
            if self.text[..at].ends_with("\r\n") {
                return at - 2;
            }
            at - word_span(self.text[..at].chars().rev())
        }
    }
}

/// A character's class for moving by words: a word's, a space's, or
/// another's.
fn class(c: char) -> u8 {
    if c.is_alphanumeric() || c == '_' {
        1
    } else if c.is_whitespace() {
        0
    } else {
        2
    }
}

/// The bytes of `chars` a move by one word crosses: a line break alone,
/// or any spaces then one run of a word's or of other characters.
fn word_span(chars: impl Iterator<Item = char>) -> usize {
    let mut chars = chars.peekable();
    if matches!(chars.peek(), Some('\n' | '\r')) {
        return 1;
    }
    let mut bytes = 0;
    while let Some(c) = chars.next_if(|&c| !matches!(c, '\n' | '\r') && c.is_whitespace()) {
        bytes += c.len_utf8();
    }
    let Some(kind) = chars.peek().map(|&c| class(c)).filter(|&kind| kind != 0) else {
        return bytes;
    };
    while let Some(c) = chars.next_if(|&c| class(c) == kind) {
        bytes += c.len_utf8();
    }
    bytes
}

/// Where each line of `text` starts.
fn line_starts(text: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(text.match_indices('\n').map(|(index, _)| index + 1))
        .collect()
}

/// The column after `c` from column `at`: a tab reaches the next stop.
const fn advance(at: usize, c: char) -> usize {
    if c == '\t' {
        (at / TAB_WIDTH + 1) * TAB_WIDTH
    } else {
        at + 1
    }
}

/// How many columns `text`, one line, takes.
#[must_use]
pub fn columns(text: &str) -> usize {
    text.chars().fold(0, advance)
}

/// Every place `query` is found in `text`, ignoring the case of ASCII
/// letters, without overlapping.
#[must_use]
pub fn find_all(text: &str, query: &str) -> Vec<Range<usize>> {
    let (haystack, needle) = (text.as_bytes(), query.as_bytes());
    let mut found = Vec::new();
    let Some(&first) = needle.first() else {
        return found;
    };
    let mut at = 0;
    while at + needle.len() <= haystack.len() {
        if haystack[at].eq_ignore_ascii_case(&first)
            && haystack[at..at + needle.len()].eq_ignore_ascii_case(needle)
        {
            found.push(at..at + needle.len());
            at += needle.len();
        } else {
            at += 1;
        }
    }
    found
}
