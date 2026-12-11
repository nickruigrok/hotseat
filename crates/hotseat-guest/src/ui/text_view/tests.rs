use std::path::PathBuf;

use hotseat_proto::Theme;

use super::*;
use crate::shell::ShellStyle;
use crate::wayland::keys::{KEY_SPACE, evdev_char};

/// Types `text` key by key, as a US keyboard would.
fn type_text(view: &mut TextView, text: &str) {
    for typed in text.chars() {
        let (key, shift) = (1..128)
            .find_map(|key| {
                [false, true]
                    .into_iter()
                    .find(|&shift| evdev_char(key, shift) == Some(typed))
                    .map(|shift| (key, shift))
            })
            .expect("a key types it");
        assert!(view.on_key(key, if shift { SHIFT } else { 0 }), "{typed}");
    }
}

/// Draws `view` filling a window of `size` at 1x; returns the pixels.
fn draw(view: &mut TextView, (width, height): (i32, i32)) -> Pixmap {
    let mut pixmap = Pixmap::new(
        u32::try_from(width).expect("width"),
        u32::try_from(height).expect("height"),
    )
    .expect("pixmap");
    let mut labels = LabelCache::new(TextRenderer::bitmap());
    let palette = ShellStyle::resolve(&Theme::default()).palette;
    let mut hits: Vec<(Rect, TextAction)> = Vec::new();
    let rect = Rect::new_clamped(0, 0, width, height);
    let mut ui = Ui::new(
        &mut pixmap,
        &mut labels,
        palette,
        (0, 0),
        rect,
        None,
        &mut hits,
    );
    view.render(&mut ui, rect, |action| action);
    pixmap
}

fn copied(view: &mut TextView) -> Vec<String> {
    std::iter::from_fn(|| view.take_request())
        .filter_map(|request| match request {
            Request::Copy(Copied::Text(text)) => Some(text),
            _ => None,
        })
        .collect()
}

#[test]
fn lines_split_on_breaks_and_a_carriage_return_is_the_breaks() {
    let buffer = TextBuffer::new("one\r\ntwo\n\nthree\r".to_owned(), false);
    assert_eq!(buffer.line_count(), 4);
    assert_eq!(
        (0..4).map(|line| buffer.line(line)).collect::<Vec<_>>(),
        ["one", "two", "", "three\r"]
    );
    assert_eq!(buffer.line_of(0), 0);
    assert_eq!(buffer.line_of(5), 1);
    assert_eq!(buffer.line_of(9), 2);
    assert_eq!(buffer.line_of(buffer.text().len()), 3);
    assert_eq!(TextBuffer::new(String::new(), true).line_count(), 1);
}

#[test]
fn columns_count_tabs_to_their_stops_and_clicks_land_on_the_nearest_boundary() {
    let buffer = TextBuffer::new("a\tbü\n\tx".to_owned(), false);
    assert_eq!(columns("a\tbü"), 6);
    assert_eq!(buffer.position(0), (0, 0));
    assert_eq!(buffer.position(2), (0, 4), "after the tab, at its stop");
    assert_eq!(
        buffer.position(5),
        (0, 6),
        "after ü, one column though two bytes"
    );
    assert_eq!(buffer.position(7), (1, 4));
    assert_eq!(buffer.offset_at(0, 1), 1, "the tab's start");
    assert_eq!(buffer.offset_at(0, 2), 1, "before the tab's middle");
    assert_eq!(buffer.offset_at(0, 3), 2, "past it");
    assert_eq!(buffer.offset_at(0, 99), 5, "past the end, the line's end");
    assert_eq!(
        buffer.offset_at(9, 0),
        6,
        "past the last line, the last line"
    );
}

/// Every line of `buffer` is where a buffer made fresh from its text has
/// it.
fn assert_lines_true(buffer: &TextBuffer) {
    let fresh = TextBuffer::new(buffer.text().to_owned(), true);
    assert_eq!(
        buffer.line_count(),
        fresh.line_count(),
        "{:?}",
        buffer.text()
    );
    for line in 0..fresh.line_count() {
        assert_eq!(
            buffer.line_range(line),
            fresh.line_range(line),
            "{:?}",
            buffer.text()
        );
    }
}

#[test]
fn edits_keep_the_line_index_true_and_undo_and_redo_restore_them() {
    let mut buffer = TextBuffer::new("alpha\nbeta\ngamma".to_owned(), true);
    let steps: [(Range<usize>, &str); 6] = [
        (5..6, ""),
        (0..0, "zero\n\n"),
        (3..9, "x\ny\nz"),
        (2..2, "\n"),
        (0..2, ""),
        (4..7, "é\n"),
    ];
    let mut texts = vec![buffer.text().to_owned()];
    for (range, text) in steps {
        let range = range.start.min(buffer.text().len())..range.end.min(buffer.text().len());
        buffer.select(range);
        assert!(buffer.insert(text) || text.is_empty());
        assert_lines_true(&buffer);
        texts.push(buffer.text().to_owned());
    }
    texts.dedup();
    for expected in texts.iter().rev().skip(1) {
        assert!(buffer.undo());
        assert_eq!(buffer.text(), expected);
        assert_lines_true(&buffer);
    }
    assert!(!buffer.undo(), "nothing more");
    while buffer.redo() {}
    assert_eq!(buffer.text(), texts.last().expect("a text"));
}

#[test]
fn typing_joins_one_undo_per_word_and_the_save_point_tracks_dirty() {
    let mut view = TextView::new(String::new(), true);
    type_text(&mut view, "hello world");
    assert_eq!(view.buffer().text(), "hello world");
    assert!(view.buffer().dirty());
    assert!(view.on_key(KEY_Z, CONTROL));
    assert_eq!(view.buffer().text(), "hello", "the second word goes first");
    view.mark_saved();
    assert!(!view.buffer().dirty());
    type_text(&mut view, "!");
    assert!(
        view.buffer().dirty(),
        "typing after a save starts its own edit"
    );
    assert!(view.on_key(KEY_Z, CONTROL));
    assert_eq!(view.buffer().text(), "hello");
    assert!(!view.buffer().dirty(), "back at the save point");
    assert!(view.on_key(KEY_Z, CONTROL | SHIFT));
    assert_eq!(view.buffer().text(), "hello!");
    assert!(view.on_key(KEY_Z, CONTROL));
    assert!(view.on_key(KEY_Y, CONTROL));
    assert_eq!(view.buffer().text(), "hello!");
    assert!(view.on_key(KEY_Z, CONTROL));
    assert!(view.on_key(KEY_Z, CONTROL));
    assert_eq!(view.buffer().text(), "");
    assert!(view.buffer().dirty(), "the save point was past here");
}

#[test]
fn the_undo_history_is_bounded_and_dirty_survives_its_oldest_edit_dropping() {
    let mut buffer = TextBuffer::new(String::new(), true);
    for _ in 0..(MAX_UNDO + 20) {
        buffer.insert("\n");
    }
    let mut undone = 0;
    while buffer.undo() {
        undone += 1;
    }
    assert_eq!(undone, MAX_UNDO);
    assert_eq!(buffer.text().len(), 20, "the oldest edits are kept done");
    assert!(buffer.dirty(), "still not what was opened");
}

#[test]
fn keys_move_select_and_edit_by_characters_words_lines_and_ends() {
    let mut view = TextView::new("let x = 10;\n\tfoo_bar(x)\nend".to_owned(), true);
    view.on_key(KEY_RIGHT, CONTROL);
    assert_eq!(view.buffer().caret(), 3, "past `let`");
    view.on_key(KEY_RIGHT, CONTROL | SHIFT);
    assert_eq!(view.buffer().selected(), " x");
    view.on_key(KEY_END, 0);
    view.on_key(KEY_DOWN, 0);
    assert_eq!(
        view.buffer().position(view.buffer().caret()),
        (1, 11),
        "the goal column"
    );
    view.on_key(KEY_DOWN, 0);
    assert_eq!(
        view.buffer().caret(),
        view.buffer().text().len(),
        "a short line ends it"
    );
    view.on_key(KEY_UP, 0);
    assert_eq!(
        view.buffer().position(view.buffer().caret()),
        (1, 11),
        "the goal is kept"
    );
    view.on_key(KEY_HOME, 0);
    view.on_key(KEY_RIGHT, CONTROL);
    assert_eq!(
        &view.buffer().text()[view.buffer().caret()..],
        "(x)\nend",
        "past the tab and the word"
    );
    view.on_key(KEY_LEFT, CONTROL);
    view.on_key(KEY_LEFT, CONTROL);
    assert_eq!(view.buffer().position(view.buffer().caret()), (1, 0));
    view.on_key(KEY_END, CONTROL | SHIFT);
    assert_eq!(view.buffer().selected(), "\tfoo_bar(x)\nend");
    view.on_key(KEY_BACKSPACE, 0);
    assert_eq!(view.buffer().text(), "let x = 10;\n");
    view.on_key(KEY_HOME, CONTROL);
    view.on_key(KEY_DELETE, 0);
    type_text(&mut view, "L");
    view.on_key(KEY_END, 0);
    view.on_key(KEY_ENTER, 0);
    view.on_key(KEY_TAB, 0);
    type_text(&mut view, "Q");
    assert_eq!(view.buffer().text(), "Let x = 10;\n\tQ\n");
    view.on_key(KEY_A, CONTROL);
    assert_eq!(view.buffer().selection(), 0..view.buffer().text().len());
}

#[test]
fn copy_and_cut_go_through_the_clipboard_and_a_paste_replaces_the_selection() {
    let mut view = TextView::new("copy me".to_owned(), true);
    view.on_key(KEY_A, CONTROL);
    assert!(view.on_key(KEY_C, CONTROL));
    assert_eq!(copied(&mut view), ["copy me"]);
    view.on_key(KEY_RIGHT, CONTROL | SHIFT);
    view.on_key(KEY_HOME, 0);
    view.on_key(KEY_RIGHT, CONTROL | SHIFT);
    assert!(view.on_key(KEY_X, CONTROL));
    assert_eq!(copied(&mut view), ["copy"]);
    assert_eq!(view.buffer().text(), " me");
    assert!(view.on_paste("paste\nit"));
    assert_eq!(view.buffer().text(), "paste\nit me");
    assert!(
        !view.on_key(KEY_C, CONTROL | ALT),
        "not a chord the view takes"
    );
    // Ctrl+X with an empty selection copies nothing and deletes nothing.
    view.on_key(KEY_END, 0);
    let before = view.buffer().text().to_owned();
    assert!(view.on_key(KEY_X, CONTROL));
    assert_eq!(copied(&mut view), Vec::<String>::new());
    assert_eq!(view.buffer().text(), before);
}

#[test]
fn crlf_line_breaks_move_and_delete_atomically() {
    let mut view = TextView::new("one\r\ntwo".to_owned(), true);
    view.on_key(KEY_END, 0);
    assert_eq!(view.buffer().caret(), 3);
    // Right at end of line 0 crosses \r\n to start of line 1 (byte 5).
    view.on_key(KEY_RIGHT, 0);
    assert_eq!(view.buffer().caret(), 5);
    assert_eq!(view.buffer().position(5), (1, 0));
    // Left at start of line 1 crosses back to end of line 0 (byte 3).
    view.on_key(KEY_LEFT, 0);
    assert_eq!(view.buffer().caret(), 3);
    // Word movement also crosses \r\n atomically.
    view.on_key(KEY_RIGHT, CONTROL);
    assert_eq!(view.buffer().caret(), 5);
    view.on_key(KEY_LEFT, CONTROL);
    assert_eq!(view.buffer().caret(), 3);
    // Backspace from start of line 1 removes the whole \r\n.
    view.on_key(KEY_RIGHT, 0);
    view.on_key(KEY_BACKSPACE, 0);
    assert_eq!(view.buffer().text(), "onetwo");

    // Delete from end of line 0 removes the whole \r\n.
    let mut view = TextView::new("one\r\ntwo".to_owned(), true);
    view.on_key(KEY_END, 0);
    view.on_key(KEY_DELETE, 0);
    assert_eq!(view.buffer().text(), "onetwo");
}

#[test]
fn undo_history_respects_the_byte_budget() {
    let chunk = "a".repeat(8 * 1024 * 1024);
    let mut buffer = TextBuffer::new(chunk.clone(), true);
    // Repeatedly replacing an 8 MiB document (16 MiB per edit) must evict
    // older edits once MAX_UNDO_BYTES (32 MiB) is exceeded, keeping dirty true.
    for _ in 0..4 {
        buffer.select_all();
        assert!(buffer.insert(&chunk));
    }
    assert!(buffer.dirty());
    let mut undone = 0;
    while buffer.undo() {
        undone += 1;
    }
    assert!(
        undone <= 2,
        "at most two 16 MiB edits fit in 32 MiB: {undone}"
    );
    assert!(
        buffer.dirty(),
        "evicted history still remembers unsaved state"
    );
}

#[test]
fn a_read_only_view_selects_and_copies_but_never_changes() {
    let mut view = TextView::new("look only".to_owned(), false);
    for key in [KEY_SPACE, KEY_ENTER, KEY_BACKSPACE, KEY_ESC] {
        assert!(!view.on_key(key, 0), "{key} is the app's");
    }
    assert!(!view.on_key(KEY_X, CONTROL));
    assert!(!view.on_key(KEY_Z, CONTROL));
    assert!(!view.on_paste("more"));
    assert!(view.on_key(KEY_END, SHIFT));
    assert!(view.on_key(KEY_C, CONTROL));
    assert_eq!(copied(&mut view), ["look only"]);
    assert_eq!(view.buffer().text(), "look only");
    assert!(!view.buffer().dirty());
}

#[test]
fn find_highlights_every_match_and_steps_through_them_round_the_ends() {
    let mut view = TextView::new("Pear pie\npear tart\nno match\nPEAR".to_owned(), true);
    assert_eq!(
        find_all(view.buffer().text(), "pear"),
        [0..4, 9..13, 28..32]
    );
    assert_eq!(find_all("aaaa", "aa"), [0..2, 2..4], "never overlapping");
    assert_eq!(
        find_all("ünï", "Ü"),
        Vec::<Range<usize>>::new(),
        "only ASCII folds"
    );
    assert_eq!(find_all("text", ""), Vec::<Range<usize>>::new());

    assert!(view.on_key(KEY_F, CONTROL));
    assert!(view.is_finding() && view.find_focused());
    assert_eq!(view.find_status(), None);
    type_text(&mut view, "pear");
    assert_eq!(view.find_status().as_deref(), Some("1 of 3"));
    assert_eq!(view.buffer().selection(), 0..4);
    view.on_key(KEY_ENTER, 0);
    assert_eq!(view.find_status().as_deref(), Some("2 of 3"));
    assert_eq!(view.buffer().selection(), 9..13);
    view.on_key(KEY_ENTER, 0);
    view.on_key(KEY_ENTER, 0);
    assert_eq!(
        view.find_status().as_deref(),
        Some("1 of 3"),
        "round to the first"
    );
    view.on_key(KEY_ENTER, SHIFT);
    assert_eq!(
        view.find_status().as_deref(),
        Some("3 of 3"),
        "and back round"
    );
    assert!(view.act(TextAction::FindPrevious, (0, 0)));
    assert_eq!(view.find_status().as_deref(), Some("2 of 3"));
    type_text(&mut view, "z");
    assert_eq!(view.find_status().as_deref(), Some("No results"));
    assert!(view.on_paste("ignored\nlines"));
    assert!(view.on_key(KEY_ESC, 0));
    assert!(!view.is_finding());
    assert_eq!(
        view.buffer().text(),
        "Pear pie\npear tart\nno match\nPEAR",
        "the find field took the keys"
    );

    // The selection on one line is what is found next.
    view.on_key(KEY_HOME, CONTROL);
    view.on_key(KEY_RIGHT, CONTROL | SHIFT);
    view.on_key(KEY_F, CONTROL);
    assert_eq!(view.find_status().as_deref(), Some("1 of 3"));
    view.on_key(KEY_ESC, 0);
    assert!(!view.is_finding());
}

#[test]
fn a_click_places_the_caret_a_double_click_selects_a_word_and_a_drag_selects() {
    let mut view = TextView::new("first line\nsecond word here\nthird".to_owned(), true);
    draw(&mut view, (600, 300));
    let advance = view.advance;
    let left = view.gutter + PAD_X;
    let x_of = |column: u16| left + to_i32((f32::from(column) * advance).round());
    let y_of = |line: i32| PAD_Y + line * LINE_HEIGHT + LINE_HEIGHT / 2;
    view.on_pointer(PointerEvent::Press {
        x: x_of(8),
        y: y_of(1),
        modifiers: 0,
    });
    assert_eq!(view.buffer().position(view.buffer().caret()), (1, 8));
    view.on_pointer(PointerEvent::Release {
        x: x_of(8),
        y: y_of(1),
    });
    view.on_pointer(PointerEvent::Press {
        x: x_of(8),
        y: y_of(1),
        modifiers: 0,
    });
    assert_eq!(view.buffer().selected(), "word", "a double click");
    view.on_pointer(PointerEvent::Release { x: 0, y: 0 });

    view.last_click = None;
    view.on_pointer(PointerEvent::Press {
        x: x_of(2),
        y: y_of(0),
        modifiers: 0,
    });
    assert!(view.on_pointer(PointerEvent::Motion {
        x: x_of(3),
        y: y_of(2)
    }));
    assert_eq!(view.buffer().selected(), "rst line\nsecond word here\nthi");
    view.on_pointer(PointerEvent::Release { x: 0, y: 0 });
    assert!(
        !view.on_pointer(PointerEvent::Motion {
            x: x_of(0),
            y: y_of(0)
        }),
        "the drag ended"
    );
    view.on_pointer(PointerEvent::Press {
        x: x_of(30),
        y: y_of(1),
        modifiers: SHIFT,
    });
    assert_eq!(
        view.buffer().selection(),
        2..27,
        "Shift extends from the anchor"
    );
    assert!(
        !view.on_pointer(PointerEvent::Press {
            x: -5,
            y: -5,
            modifiers: 0
        }),
        "outside"
    );
    assert_eq!(view.cursor(Some((x_of(1), y_of(0)))), Some("text"));
}

#[test]
fn it_draws_and_scrolls_long_text_keeping_the_caret_in_view() {
    let text = (1..=200).fold(String::new(), |text, n| {
        text + &format!("line {n}\t{}\n", "x".repeat(n))
    });
    let mut view = TextView::new(text, true);
    let pixmap = draw(&mut view, (500, 300));
    assert!(
        pixmap.pixels().iter().any(|pixel| pixel.alpha() > 0),
        "draws"
    );
    assert!(view.on_scroll(100, 100, (0.0, 120.0), true));
    view.finish_animations();
    draw(&mut view, (500, 300));
    assert_eq!(view.scroll.offset(), 120);
    assert!(view.on_scroll(100, 100, (0.0, -20.0), false));
    assert_eq!(view.scroll.offset(), 100, "a touchpad moves it at once");
    view.on_key(KEY_END, CONTROL);
    draw(&mut view, (500, 300));
    assert_eq!(
        view.scroll.offset(),
        view.max_scroll.1,
        "scrolled to the end"
    );
    assert_eq!(view.scroll_x, 0, "the last line is empty");
    view.on_key(KEY_UP, 0);
    view.on_key(KEY_END, 0);
    draw(&mut view, (500, 300));
    assert!(view.scroll_x > 0, "across to the caret");
    view.set_modifiers(SHIFT);
    assert!(view.on_scroll(100, 100, (0.0, -10_000.0), true));
    assert_eq!(view.scroll_x, 0);
    assert!(!view.on_scroll(9_000, 100, (0.0, 10.0), true), "outside");
    let mut found = TextView::new("abc".to_owned(), false).with_notice("Showing first 256 KB");
    found.open_find();
    let pixmap = draw(&mut found, (400, 200));
    assert!(pixmap.pixels().iter().any(|pixel| pixel.alpha() > 0));
    assert_eq!(found.area.height(), 200 - FIND_BAR - NOTICE_BAR);
}

#[test]
fn a_touchpad_scrolls_long_lines_across_and_a_wheel_with_shift_does_too() {
    let text = format!("{}\n", "x".repeat(400)).repeat(100);
    let mut view = TextView::new(text, false);
    draw(&mut view, (500, 300));
    let max_x = view.max_scroll.0;
    assert!(max_x > 0, "the lines run past the page");

    // Across and down at once, as two fingers move.
    assert!(view.on_scroll(100, 100, (30.0, 20.0), false));
    assert_eq!((view.scroll_x, view.scroll.offset()), (30, 20));
    // Across alone leaves the page where it is, within the lines.
    assert!(view.on_scroll(100, 100, (100_000.0, 0.0), false));
    assert_eq!((view.scroll_x, view.scroll.offset()), (max_x, 20));
    assert!(!view.on_scroll(100, 100, (5.0, 0.0), false), "at the end");
    assert!(view.on_scroll(100, 100, (-100_000.0, 0.0), false));
    assert_eq!(view.scroll_x, 0);

    // A wheel that only turns down scrolls across with Shift held.
    view.set_modifiers(SHIFT);
    assert!(view.on_scroll(100, 100, (0.0, 48.0), true));
    assert_eq!((view.scroll_x, view.scroll.offset()), (48, 20));
}

#[test]
fn long_lines_are_set_in_chunks_of_the_columns_in_view() {
    let line = format!("{}\tend", "a".repeat(130));
    let all = chunks(&line, 0, 1000);
    assert_eq!(
        all.iter().map(|(column, _)| *column).collect::<Vec<_>>(),
        [0, 64, 128]
    );
    assert_eq!(all[2].1, "aa  end", "the tab as spaces to its stop");
    let late = chunks(&line, 100, 140);
    assert_eq!(
        late.iter().map(|(column, _)| *column).collect::<Vec<_>>(),
        [64, 128]
    );
    assert!(chunks("    ", 0, 100).is_empty(), "nothing to draw");
    assert_eq!(chunks("a\u{1}b", 0, 10), [(0, "a b".to_owned())]);
}

/// A fresh folder, deleted when dropped.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("hotseat-text-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("dir");
        Self(path)
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, bytes).expect("writes");
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn only_text_is_loaded_whole_or_its_first_part_to_read() {
    let dir = Dir::new("load");
    let notes = dir.file("notes.md", "# Notes\nü".as_bytes());
    let binary = dir.file("app.bin", b"ELF\0\x01\x02");
    let latin = dir.file("latin.txt", b"caf\xe9 au lait");
    assert_eq!(
        load(&notes, 64, false),
        Ok(Loaded {
            text: "# Notes\nü".to_owned(),
            truncated: false
        })
    );
    assert_eq!(load(&binary, 64, false), Err(TextError::Binary));
    assert_eq!(load(&binary, 64, true), Err(TextError::Binary));
    assert_eq!(
        load(&latin, 64, false),
        Err(TextError::NotUtf8),
        "saving would change it"
    );
    assert_eq!(
        load(&latin, 64, true).expect("reads").text,
        "caf\u{FFFD} au lait"
    );
    assert_eq!(load(&notes, 4, false), Err(TextError::TooLarge));
    // Cut inside ü: the character is left out whole.
    assert_eq!(
        load(&notes, 9, true),
        Ok(Loaded {
            text: "# Notes\n".to_owned(),
            truncated: true
        })
    );
    assert_eq!(
        load(&dir.0.join("missing"), 64, true),
        Err(TextError::Unreadable)
    );
    std::os::unix::fs::symlink(&notes, dir.0.join("link.md")).expect("link");
    assert_eq!(
        load(&dir.0.join("link.md"), 64, true),
        Err(TextError::Unreadable)
    );
}
