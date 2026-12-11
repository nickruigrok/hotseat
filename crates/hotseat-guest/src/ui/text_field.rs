//! A one-line text field's text, caret and selection, edited by keys: the
//! model under [`super::widgets::Ui::field_text`], which draws it.

use std::ops::Range;

use crate::wayland::keys::{
    ALT, CAPS_LOCK, CONTROL, KEY_A, KEY_BACKSPACE, KEY_DELETE, KEY_END, KEY_HOME, KEY_LEFT,
    KEY_RIGHT, SHIFT, evdev_char,
};

/// The character `key` types with `modifiers` held on the US keyboard
/// every app is given, its letter's case turned by Caps Lock; none for a
/// key that types nothing or a chord with Ctrl or Alt.
pub(crate) fn typed_char(key: u32, modifiers: u32) -> Option<char> {
    if modifiers & (CONTROL | ALT) != 0 {
        return None;
    }
    let shift = modifiers & SHIFT != 0;
    let typed = evdev_char(key, shift)?;
    // Caps Lock turns letters alone, and Shift turns them back.
    Some(
        if modifiers & CAPS_LOCK != 0 && typed.is_ascii_alphabetic() {
            if shift {
                typed.to_ascii_lowercase()
            } else {
                typed.to_ascii_uppercase()
            }
        } else {
            typed
        },
    )
}

/// A line of text with a caret and a selection, in byte offsets on
/// character boundaries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextField {
    text: String,
    caret: usize,
    /// Where the selection started: it runs from here to the caret.
    anchor: usize,
    /// A click at this window x, placed when the field is next drawn.
    click: Option<i32>,
}

impl TextField {
    /// The longest text, in bytes: a file name's limit.
    pub const MAX_BYTES: usize = 255;

    /// A field holding `text`, its caret at the end.
    #[must_use]
    pub fn new(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            caret: text.len(),
            anchor: text.len(),
            click: None,
        }
    }

    /// The text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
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

    /// Selects `range`, its end the caret, kept within the text and on
    /// character boundaries.
    pub fn select(&mut self, range: Range<usize>) {
        self.anchor = self.text.floor_char_boundary(range.start);
        self.caret = self.text.floor_char_boundary(range.end);
    }

    /// Selects the whole text.
    pub fn select_all(&mut self) {
        self.select(0..self.text.len());
    }

    /// Empties the field.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Puts `text` in place of the selection, as a paste: one line, so
    /// control characters and line breaks are left out, and only as much
    /// as fits in [`TextField::MAX_BYTES`]. Returns whether anything
    /// changed.
    pub fn insert(&mut self, text: &str) -> bool {
        let selection = self.selection();
        let mut room = Self::MAX_BYTES.saturating_sub(self.text.len() - selection.len());
        let mut pasted = String::new();
        for c in text.chars().filter(|c| !c.is_control()) {
            let Some(left) = room.checked_sub(c.len_utf8()) else {
                break;
            };
            room = left;
            pasted.push(c);
        }
        if pasted.is_empty() && selection.is_empty() {
            return false;
        }
        self.text.replace_range(selection.clone(), &pasted);
        let caret = selection.start + pasted.len();
        self.select(caret..caret);
        true
    }

    /// Places the caret at window x `window_x` when the field is next
    /// drawn: only drawing can measure the text.
    pub fn click_at(&mut self, window_x: i32) {
        self.click = Some(window_x);
    }

    /// The click waiting to be placed, if any.
    pub(crate) const fn take_click(&mut self) -> Option<i32> {
        self.click.take()
    }

    /// Edits the text for `key` with `modifiers` held: Ctrl+A selects all,
    /// Backspace and Delete remove the selection or one character,
    /// Left and Right move or, with Shift, extend, Home and End jump, and a
    /// printable key replaces the selection (refused past
    /// [`TextField::MAX_BYTES`]), its letter's case turned by Caps Lock.
    /// Returns whether the field took the key: Enter, Esc, Tab, Up, Down
    /// and other chords are left to the app.
    pub fn edit(&mut self, key: u32, modifiers: u32) -> bool {
        let shift = modifiers & SHIFT != 0;
        if modifiers & CONTROL != 0 {
            if key == KEY_A && modifiers & ALT == 0 {
                self.select_all();
                return true;
            }
            return false;
        }
        match key {
            KEY_BACKSPACE => self.remove(self.before(self.caret)),
            KEY_DELETE => self.remove(self.after(self.caret)),
            KEY_LEFT | KEY_RIGHT => {
                let selection = self.selection();
                let caret = match (shift, selection.is_empty(), key == KEY_LEFT) {
                    (false, false, true) => selection.start,
                    (false, false, false) => selection.end,
                    (_, _, true) => self.before(self.caret),
                    (_, _, false) => self.after(self.caret),
                };
                self.move_caret(caret, shift);
            }
            KEY_HOME => self.move_caret(0, shift),
            KEY_END => self.move_caret(self.text.len(), shift),
            _ if modifiers & ALT != 0 => return false,
            _ => {
                let Some(typed) = typed_char(key, modifiers) else {
                    return false;
                };
                let selection = self.selection();
                if self.text.len() - selection.len() + typed.len_utf8() <= Self::MAX_BYTES {
                    self.text
                        .replace_range(selection.clone(), typed.encode_utf8(&mut [0; 4]));
                    let caret = selection.start + typed.len_utf8();
                    self.select(caret..caret);
                }
            }
        }
        true
    }

    /// Removes the selection or, when nothing is selected, the text
    /// between the caret and `to`.
    fn remove(&mut self, to: usize) {
        let selection = self.selection();
        let range = if selection.is_empty() {
            self.caret.min(to)..self.caret.max(to)
        } else {
            selection
        };
        self.text.replace_range(range.clone(), "");
        self.select(range.start..range.start);
    }

    fn move_caret(&mut self, caret: usize, extend: bool) {
        self.caret = caret;
        if !extend {
            self.anchor = caret;
        }
    }

    /// The character boundary before `at`.
    fn before(&self, at: usize) -> usize {
        self.text[..at]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    /// The character boundary after `at`.
    fn after(&self, at: usize) -> usize {
        self.text[at..]
            .chars()
            .next()
            .map_or(at, |next| at + next.len_utf8())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wayland::keys::{KEY_1, KEY_C, KEY_ENTER, KEY_ESC, KEY_TAB, KEY_UP, KEY_X};

    /// Types `text` key by key, as a US keyboard would.
    fn type_text(field: &mut TextField, text: &str) {
        for typed in text.chars() {
            let (key, shift) = (1..128)
                .find_map(|key| {
                    [false, true]
                        .into_iter()
                        .find(|&shift| evdev_char(key, shift) == Some(typed))
                        .map(|shift| (key, shift))
                })
                .expect("a key types it");
            assert!(field.edit(key, if shift { SHIFT } else { 0 }), "{typed}");
        }
    }

    #[test]
    fn keys_type_move_select_and_delete() {
        let mut field = TextField::new("report.pdf");
        field.select(0..6);
        type_text(&mut field, "Q1_Sales");
        assert_eq!(field.text(), "Q1_Sales.pdf");
        assert_eq!(field.selection(), 8..8);

        assert!(field.edit(KEY_LEFT, SHIFT));
        assert!(field.edit(KEY_LEFT, SHIFT));
        assert_eq!(field.selection(), 6..8);
        assert!(field.edit(KEY_BACKSPACE, 0));
        assert_eq!(field.text(), "Q1_Sal.pdf");
        assert!(field.edit(KEY_BACKSPACE, 0));
        assert_eq!(field.text(), "Q1_Sa.pdf");
        assert!(field.edit(KEY_HOME, 0));
        assert!(field.edit(KEY_DELETE, 0));
        assert_eq!(field.text(), "1_Sa.pdf");
        assert!(field.edit(KEY_END, SHIFT));
        assert_eq!(field.selection(), 0..8);
        assert!(field.edit(KEY_RIGHT, 0), "collapses to the selection's end");
        assert_eq!(field.selection(), 8..8);
        assert!(field.edit(KEY_A, CONTROL));
        assert_eq!(field.selection(), 0..8);
        type_text(&mut field, "a b");
        assert_eq!(field.text(), "a b");
    }

    #[test]
    fn edits_stay_on_character_boundaries() {
        let mut field = TextField::new("aü€");
        assert!(field.edit(KEY_LEFT, 0));
        assert_eq!(field.caret(), 3);
        assert!(field.edit(KEY_BACKSPACE, 0));
        assert_eq!(field.text(), "a€");
        field.select(2..2);
        assert_eq!(field.caret(), 1, "inside a character, the caret steps back");
        assert!(field.edit(KEY_DELETE, 0));
        assert_eq!(field.text(), "a");
    }

    #[test]
    fn caps_lock_turns_letters_and_nothing_else() {
        let mut field = TextField::default();
        for (key, modifiers) in [
            (KEY_A, CAPS_LOCK),
            (KEY_A, CAPS_LOCK | SHIFT),
            (KEY_1, CAPS_LOCK),
            (KEY_1, CAPS_LOCK | SHIFT),
            (KEY_A, 0),
        ] {
            assert!(field.edit(key, modifiers));
        }
        assert_eq!(field.text(), "Aa1!a");
    }

    #[test]
    fn a_paste_replaces_the_selection_on_one_line_within_the_limit() {
        let mut field = TextField::new("report.pdf");
        field.select(0..6);
        assert!(field.insert("Q1\tSales\r\n"));
        assert_eq!(field.text(), "Q1Sales.pdf");
        assert_eq!(field.selection(), 7..7);
        assert!(!field.insert("\n"), "nothing to put in or take out");

        let mut field = TextField::new(&"x".repeat(TextField::MAX_BYTES - 2));
        assert!(field.insert("aü€"));
        assert_eq!(
            field.text(),
            format!("{}a", "x".repeat(TextField::MAX_BYTES - 2)),
            "whole characters, only as many as fit"
        );

        let over = "x".repeat(TextField::MAX_BYTES + 10);
        let mut field = TextField::new(&over);
        assert!(!field.insert("more"), "over-limit field never underflows");
        assert_eq!(field.text(), over);
    }

    #[test]
    fn the_app_keeps_its_own_keys_and_names_stay_short() {
        let mut field = TextField::new("name");
        for key in [KEY_ENTER, KEY_ESC, KEY_TAB, KEY_UP] {
            assert!(!field.edit(key, 0), "{key}");
        }
        assert!(!field.edit(KEY_C, CONTROL), "Ctrl+C is the app's");
        assert!(!field.edit(KEY_X, ALT));
        assert_eq!(field.text(), "name");

        let mut field = TextField::new(&"x".repeat(TextField::MAX_BYTES));
        type_text(&mut field, "y");
        assert_eq!(
            field.text().len(),
            TextField::MAX_BYTES,
            "refused past the limit"
        );
        field.select(0..1);
        type_text(&mut field, "y");
        assert!(field.text().starts_with('y'), "replacing fits");
        field.clear();
        assert_eq!(field, TextField::default());
    }
}
