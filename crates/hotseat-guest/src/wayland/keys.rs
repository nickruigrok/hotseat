//! Keys: DOM `KeyboardEvent.code`s as Linux evdev key codes, the keyboard
//! map apps receive, and the key presses that type text or a chord.

use hotseat_proto::InputEvent;

/// The XKB keymap every app receives: a US layout on evdev key codes,
/// resolved by the app's own xkbcommon from the Seat image's
/// xkeyboard-config. Ends in the NUL the protocol counts in its size.
pub(super) const KEYMAP: &str = "xkb_keymap {\n\
    \txkb_keycodes { include \"evdev+aliases(qwerty)\" };\n\
    \txkb_types { include \"complete\" };\n\
    \txkb_compat { include \"complete\" };\n\
    \txkb_symbols { include \"pc+us+inet(evdev)\" };\n\
    };\n\0";

/// Modifier bits of the keymap's real modifiers.
pub(crate) const SHIFT: u32 = 1 << 0;
pub(crate) const CAPS_LOCK: u32 = 1 << 1;
pub(crate) const CONTROL: u32 = 1 << 2;
pub(crate) const ALT: u32 = 1 << 3;
pub(super) const LOGO: u32 = 1 << 6;

/// Evdev key codes the built-in apps handle (`linux/input-event-codes.h`).
pub(crate) const KEY_ESC: u32 = 1;
pub(crate) const KEY_1: u32 = 2;
pub(crate) const KEY_0: u32 = 11;
pub(crate) const KEY_MINUS: u32 = 12;
pub(crate) const KEY_EQUAL: u32 = 13;
pub(crate) const KEY_BACKSPACE: u32 = 14;
pub(crate) const KEY_TAB: u32 = 15;
pub(crate) const KEY_W: u32 = 17;
pub(crate) const KEY_R: u32 = 19;
pub(crate) const KEY_Y: u32 = 21;
pub(crate) const KEY_ENTER: u32 = 28;
pub(crate) const KEY_A: u32 = 30;
pub(crate) const KEY_S: u32 = 31;
pub(crate) const KEY_F: u32 = 33;
pub(crate) const KEY_H: u32 = 35;
pub(crate) const KEY_L: u32 = 38;
pub(crate) const KEY_Z: u32 = 44;
pub(crate) const KEY_X: u32 = 45;
pub(crate) const KEY_C: u32 = 46;
pub(crate) const KEY_V: u32 = 47;
pub(crate) const KEY_N: u32 = 49;
pub(crate) const KEY_SPACE: u32 = 57;
pub(crate) const KEY_F2: u32 = 60;
pub(crate) const KEY_F5: u32 = 63;
pub(crate) const KEY_KPMINUS: u32 = 74;
pub(crate) const KEY_KPPLUS: u32 = 78;
pub(crate) const KEY_KPENTER: u32 = 96;
pub(crate) const KEY_HOME: u32 = 102;
pub(crate) const KEY_UP: u32 = 103;
pub(crate) const KEY_PAGEUP: u32 = 104;
pub(crate) const KEY_LEFT: u32 = 105;
pub(crate) const KEY_RIGHT: u32 = 106;
pub(crate) const KEY_END: u32 = 107;
pub(crate) const KEY_DOWN: u32 = 108;
pub(crate) const KEY_PAGEDOWN: u32 = 109;
pub(crate) const KEY_DELETE: u32 = 111;

/// DOM codes and their evdev key codes (`linux/input-event-codes.h`).
const CODES: &[(&str, u32)] = &[
    ("Escape", 1),
    ("Digit1", 2),
    ("Digit2", 3),
    ("Digit3", 4),
    ("Digit4", 5),
    ("Digit5", 6),
    ("Digit6", 7),
    ("Digit7", 8),
    ("Digit8", 9),
    ("Digit9", 10),
    ("Digit0", 11),
    ("Minus", 12),
    ("Equal", 13),
    ("Backspace", 14),
    ("Tab", 15),
    ("KeyQ", 16),
    ("KeyW", 17),
    ("KeyE", 18),
    ("KeyR", 19),
    ("KeyT", 20),
    ("KeyY", 21),
    ("KeyU", 22),
    ("KeyI", 23),
    ("KeyO", 24),
    ("KeyP", 25),
    ("BracketLeft", 26),
    ("BracketRight", 27),
    ("Enter", 28),
    ("ControlLeft", 29),
    ("KeyA", 30),
    ("KeyS", 31),
    ("KeyD", 32),
    ("KeyF", 33),
    ("KeyG", 34),
    ("KeyH", 35),
    ("KeyJ", 36),
    ("KeyK", 37),
    ("KeyL", 38),
    ("Semicolon", 39),
    ("Quote", 40),
    ("Backquote", 41),
    ("ShiftLeft", 42),
    ("Backslash", 43),
    ("KeyZ", 44),
    ("KeyX", 45),
    ("KeyC", 46),
    ("KeyV", 47),
    ("KeyB", 48),
    ("KeyN", 49),
    ("KeyM", 50),
    ("Comma", 51),
    ("Period", 52),
    ("Slash", 53),
    ("ShiftRight", 54),
    ("NumpadMultiply", 55),
    ("AltLeft", 56),
    ("Space", 57),
    ("CapsLock", 58),
    ("F1", 59),
    ("F2", 60),
    ("F3", 61),
    ("F4", 62),
    ("F5", 63),
    ("F6", 64),
    ("F7", 65),
    ("F8", 66),
    ("F9", 67),
    ("F10", 68),
    ("NumLock", 69),
    ("ScrollLock", 70),
    ("Numpad7", 71),
    ("Numpad8", 72),
    ("Numpad9", 73),
    ("NumpadSubtract", 74),
    ("Numpad4", 75),
    ("Numpad5", 76),
    ("Numpad6", 77),
    ("NumpadAdd", 78),
    ("Numpad1", 79),
    ("Numpad2", 80),
    ("Numpad3", 81),
    ("Numpad0", 82),
    ("NumpadDecimal", 83),
    ("IntlBackslash", 86),
    ("F11", 87),
    ("F12", 88),
    ("NumpadEnter", 96),
    ("ControlRight", 97),
    ("NumpadDivide", 98),
    ("PrintScreen", 99),
    ("AltRight", 100),
    ("Home", 102),
    ("ArrowUp", 103),
    ("PageUp", 104),
    ("ArrowLeft", 105),
    ("ArrowRight", 106),
    ("End", 107),
    ("ArrowDown", 108),
    ("PageDown", 109),
    ("Insert", 110),
    ("Delete", 111),
    ("Pause", 119),
    ("MetaLeft", 125),
    ("MetaRight", 126),
    ("ContextMenu", 127),
];

/// Key names a chord may use, besides DOM codes and single characters.
const NAMES: &[(&str, &str)] = &[
    ("enter", "Enter"),
    ("return", "Enter"),
    ("escape", "Escape"),
    ("esc", "Escape"),
    ("tab", "Tab"),
    ("backspace", "Backspace"),
    ("delete", "Delete"),
    ("del", "Delete"),
    ("space", "Space"),
    ("up", "ArrowUp"),
    ("down", "ArrowDown"),
    ("left", "ArrowLeft"),
    ("right", "ArrowRight"),
    ("arrowup", "ArrowUp"),
    ("arrowdown", "ArrowDown"),
    ("arrowleft", "ArrowLeft"),
    ("arrowright", "ArrowRight"),
    ("home", "Home"),
    ("end", "End"),
    ("pageup", "PageUp"),
    ("pagedown", "PageDown"),
    ("insert", "Insert"),
    ("capslock", "CapsLock"),
    ("printscreen", "PrintScreen"),
    ("print", "PrintScreen"),
    ("menu", "ContextMenu"),
    ("contextmenu", "ContextMenu"),
    ("f1", "F1"),
    ("f2", "F2"),
    ("f3", "F3"),
    ("f4", "F4"),
    ("f5", "F5"),
    ("f6", "F6"),
    ("f7", "F7"),
    ("f8", "F8"),
    ("f9", "F9"),
    ("f10", "F10"),
    ("f11", "F11"),
    ("f12", "F12"),
];

const MODIFIER_NAMES: &[(&str, &str)] = &[
    ("ctrl", "ControlLeft"),
    ("control", "ControlLeft"),
    ("shift", "ShiftLeft"),
    ("alt", "AltLeft"),
    ("option", "AltLeft"),
    ("meta", "MetaLeft"),
    ("super", "MetaLeft"),
    ("cmd", "MetaLeft"),
    ("command", "MetaLeft"),
    ("win", "MetaLeft"),
];

/// Characters typed without Shift on a US keyboard, and their keys.
const PLAIN: &[(char, &str)] = &[
    (' ', "Space"),
    ('\n', "Enter"),
    ('\t', "Tab"),
    ('-', "Minus"),
    ('=', "Equal"),
    ('[', "BracketLeft"),
    (']', "BracketRight"),
    ('\\', "Backslash"),
    (';', "Semicolon"),
    ('\'', "Quote"),
    ('`', "Backquote"),
    (',', "Comma"),
    ('.', "Period"),
    ('/', "Slash"),
];

/// Characters typed with Shift on a US keyboard, and their keys.
const SHIFTED: &[(char, &str)] = &[
    ('_', "Minus"),
    ('+', "Equal"),
    ('{', "BracketLeft"),
    ('}', "BracketRight"),
    ('|', "Backslash"),
    (':', "Semicolon"),
    ('"', "Quote"),
    ('~', "Backquote"),
    ('<', "Comma"),
    ('>', "Period"),
    ('?', "Slash"),
    ('!', "Digit1"),
    ('@', "Digit2"),
    ('#', "Digit3"),
    ('$', "Digit4"),
    ('%', "Digit5"),
    ('^', "Digit6"),
    ('&', "Digit7"),
    ('*', "Digit8"),
    ('(', "Digit9"),
    (')', "Digit0"),
];

const LETTERS: [&str; 26] = [
    "KeyA", "KeyB", "KeyC", "KeyD", "KeyE", "KeyF", "KeyG", "KeyH", "KeyI", "KeyJ", "KeyK", "KeyL",
    "KeyM", "KeyN", "KeyO", "KeyP", "KeyQ", "KeyR", "KeyS", "KeyT", "KeyU", "KeyV", "KeyW", "KeyX",
    "KeyY", "KeyZ",
];

const DIGITS: [&str; 10] = [
    "Digit0", "Digit1", "Digit2", "Digit3", "Digit4", "Digit5", "Digit6", "Digit7", "Digit8",
    "Digit9",
];

/// The evdev key code of a DOM `KeyboardEvent.code`.
#[must_use]
pub(super) fn evdev_code(code: &str) -> Option<u32> {
    CODES
        .iter()
        .find(|(name, _)| *name == code)
        .map(|&(_, key)| key)
}

/// The modifier bit a key holds down, if it is a modifier.
#[must_use]
pub(super) fn modifier_bit(code: &str) -> Option<u32> {
    match code {
        "ShiftLeft" | "ShiftRight" => Some(SHIFT),
        "ControlLeft" | "ControlRight" => Some(CONTROL),
        "AltLeft" | "AltRight" => Some(ALT),
        "MetaLeft" | "MetaRight" => Some(LOGO),
        _ => None,
    }
}

/// The printable US-keyboard character typed by DOM `code` with `shift`,
/// matching [`type_text`].
#[must_use]
pub(crate) fn key_char(code: &str, shift: bool) -> Option<char> {
    if shift {
        if let Some(&(ch, _)) = SHIFTED.iter().find(|&&(_, key)| key == code) {
            return Some(ch);
        }
        if let Some(index) = LETTERS.iter().position(|&key| key == code) {
            return u8::try_from(index)
                .ok()
                .map(|offset| (b'A' + offset) as char);
        }
        if code == "Space" {
            return Some(' ');
        }
        return None;
    }
    if let Some(&(ch, _)) = PLAIN.iter().find(|&&(_, key)| key == code) {
        return (!ch.is_control()).then_some(ch);
    }
    if let Some(index) = LETTERS.iter().position(|&key| key == code) {
        return u8::try_from(index)
            .ok()
            .map(|offset| (b'a' + offset) as char);
    }
    if let Some(index) = DIGITS.iter().position(|&key| key == code) {
        return u8::try_from(index)
            .ok()
            .map(|offset| (b'0' + offset) as char);
    }
    None
}

/// The printable character evdev `key` types with `shift` on the US
/// keyboard every app is given.
#[must_use]
pub(crate) fn evdev_char(key: u32, shift: bool) -> Option<char> {
    let &(code, _) = CODES.iter().find(|&&(_, code)| code == key)?;
    key_char(code, shift)
}

/// The key that types `c` on a US keyboard, and whether it needs Shift.
fn char_key(c: char) -> Option<(&'static str, bool)> {
    if c.is_ascii_lowercase() {
        return LETTERS
            .get(usize::from(c as u8 - b'a'))
            .map(|&key| (key, false));
    }
    if c.is_ascii_uppercase() {
        return LETTERS
            .get(usize::from(c as u8 - b'A'))
            .map(|&key| (key, true));
    }
    if c.is_ascii_digit() {
        return DIGITS
            .get(usize::from(c as u8 - b'0'))
            .map(|&key| (key, false));
    }
    let find = |table: &[(char, &'static str)]| {
        table
            .iter()
            .find(|(typed, _)| *typed == c)
            .map(|&(_, key)| key)
    };
    find(PLAIN)
        .map(|key| (key, false))
        .or_else(|| find(SHIFTED).map(|key| (key, true)))
}

fn key_event(code: &str, down: bool) -> InputEvent {
    let code = code.to_owned();
    if down {
        InputEvent::KeyDown { keysym: 0, code }
    } else {
        InputEvent::KeyUp { keysym: 0, code }
    }
}

/// The key presses that type `text` on a US keyboard.
///
/// # Errors
///
/// The first character no key types; nothing is typed then.
pub(crate) fn type_text(text: &str) -> Result<Vec<InputEvent>, char> {
    let mut events = Vec::with_capacity(text.len() * 2);
    for c in text.chars() {
        let (key, shift) = char_key(c).ok_or(c)?;
        if shift {
            events.push(key_event("ShiftLeft", true));
        }
        events.push(key_event(key, true));
        events.push(key_event(key, false));
        if shift {
            events.push(key_event("ShiftLeft", false));
        }
    }
    Ok(events)
}

/// The key presses of a chord such as `Ctrl+Shift+T`, `Alt+F4` or
/// `Enter`: modifiers down, the key down and up, modifiers up.
///
/// # Errors
///
/// `None` for a chord with an unknown key or no key.
pub(super) fn chord(chord: &str) -> Option<Vec<InputEvent>> {
    let mut parts: Vec<&str> = chord.split('+').map(str::trim).collect();
    // `Ctrl++` presses the `+` key: its empty pieces are the key.
    if chord == "+" || chord.ends_with("++") {
        while parts.last() == Some(&"") {
            parts.pop();
        }
        parts.push("+");
    }
    let (key, modifiers) = parts.split_last()?;
    let mut held: Vec<&'static str> = Vec::new();
    for name in modifiers {
        let lower = name.to_ascii_lowercase();
        let code = MODIFIER_NAMES
            .iter()
            .find(|(alias, _)| *alias == lower)
            .map(|&(_, code)| code)?;
        if !held.contains(&code) {
            held.push(code);
        }
    }
    let lower = key.to_ascii_lowercase();
    let key = if let Some(&(_, code)) = NAMES.iter().find(|(alias, _)| *alias == lower) {
        code
    } else if let Some(&(code, _)) = CODES.iter().find(|(code, _)| code == key) {
        code
    } else {
        let mut chars = key.chars();
        let (Some(c), None) = (chars.next(), chars.next()) else {
            return None;
        };
        let (code, shift) = char_key(c)?;
        // A capital letter alone in a chord is the letter's key.
        if shift && !c.is_ascii_uppercase() && !held.contains(&"ShiftLeft") {
            held.push("ShiftLeft");
        }
        code
    };
    let mut events: Vec<InputEvent> = held.iter().map(|code| key_event(code, true)).collect();
    events.push(key_event(key, true));
    events.push(key_event(key, false));
    events.extend(held.iter().rev().map(|code| key_event(code, false)));
    Some(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codes(events: &[InputEvent]) -> Vec<String> {
        events
            .iter()
            .map(|event| match event {
                InputEvent::KeyDown { code, .. } => format!("+{code}"),
                InputEvent::KeyUp { code, .. } => format!("-{code}"),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn every_code_has_one_evdev_key() {
        assert_eq!(evdev_code("KeyA"), Some(30));
        assert_eq!(evdev_code("Enter"), Some(28));
        assert_eq!(evdev_code("ArrowLeft"), Some(105));
        assert_eq!(evdev_code("NoSuchKey"), None);
        for (index, (code, key)) in CODES.iter().enumerate() {
            for (other, other_key) in &CODES[index + 1..] {
                assert_ne!(code, other);
                assert_ne!(key, other_key, "{code} and {other}");
            }
        }
        let named = NAMES.iter().chain(MODIFIER_NAMES).map(|(_, code)| code);
        let typed = PLAIN.iter().chain(SHIFTED).map(|(_, code)| code);
        for code in named.chain(typed) {
            assert!(evdev_code(code).is_some(), "{code}");
        }
    }

    #[test]
    fn typing_presses_shift_only_where_the_character_needs_it() {
        let events = type_text("aB!").expect("types");
        assert_eq!(
            codes(&events),
            [
                "+KeyA",
                "-KeyA",
                "+ShiftLeft",
                "+KeyB",
                "-KeyB",
                "-ShiftLeft",
                "+ShiftLeft",
                "+Digit1",
                "-Digit1",
                "-ShiftLeft",
            ]
        );
        assert_eq!(type_text("caf\u{e9}"), Err('\u{e9}'));
    }

    #[test]
    fn chords_hold_modifiers_around_the_key() {
        assert_eq!(
            codes(&chord("Ctrl+Shift+t").expect("chord")),
            [
                "+ControlLeft",
                "+ShiftLeft",
                "+KeyT",
                "-KeyT",
                "-ShiftLeft",
                "-ControlLeft"
            ]
        );
        assert_eq!(
            codes(&chord("alt+F4").expect("chord")),
            ["+AltLeft", "+F4", "-F4", "-AltLeft"]
        );
        assert_eq!(codes(&chord("Enter").expect("chord")), ["+Enter", "-Enter"]);
        for print in ["Print", "PrintScreen"] {
            assert_eq!(
                codes(&chord(print).expect("chord")),
                ["+PrintScreen", "-PrintScreen"]
            );
        }
        assert_eq!(
            codes(&chord("Ctrl++").expect("chord")),
            [
                "+ControlLeft",
                "+ShiftLeft",
                "+Equal",
                "-Equal",
                "-ShiftLeft",
                "-ControlLeft"
            ]
        );
        for bad in ["", "Ctrl+", "Hyper+A", "Ctrl+Nope", "\u{e9}"] {
            assert_eq!(chord(bad), None, "{bad:?}");
        }
    }
}
