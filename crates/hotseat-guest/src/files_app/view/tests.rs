use std::fs::File;
use std::sync::atomic::{AtomicU32, Ordering};

use hotseat_proto::{ColorScheme, Theme, Viewport};

use super::*;
use crate::shell::TextRenderer;
use crate::wayland::keys::evdev_char;

/// A home of its own for one test, removed when it ends.
struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "hotseat-files-app-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("files")).expect("files");
        Self(root)
    }

    fn files(&self) -> PathBuf {
        self.0.join("files")
    }

    /// Files open on the files folder, with `made` made in it first.
    fn view(&self, made: &[&str]) -> FilesView {
        for path in made {
            let path = self.files().join(path);
            if let Some(dir) = path.to_str().and_then(|path| path.strip_suffix('/')) {
                std::fs::create_dir_all(dir).expect("folder");
            } else {
                std::fs::create_dir_all(path.parent().expect("a parent")).expect("folder");
                std::fs::write(&path, path.to_string_lossy().as_bytes()).expect("file");
            }
        }
        let info = ShellInfo {
            theme: Theme::Mode(ColorScheme::Light),
            scheme: ColorScheme::Light,
            viewport: Viewport::default(),
            xwayland_active: false,
            files_dir: self.files(),
            apps_count: 3,
            version: "0.0.0".to_owned(),
        };
        let mut view = FilesView::new(info, self.0.clone());
        draw(&mut view);
        view
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn draw(view: &mut FilesView) {
    let (width, height) = super::super::WINDOW_SIZE;
    draw_at(view, (width, height));
}

fn draw_at(view: &mut FilesView, (width, height): (u32, u32)) {
    let mut pixmap = Pixmap::new(width, height).expect("pixmap");
    let mut labels = LabelCache::new(TextRenderer::bitmap());
    view.on_resize(width, height);
    view.render(&mut pixmap, &mut labels, width, height);
}

fn center(view: &FilesView, action: Action) -> (i32, i32) {
    let (rect, _) = view
        .hits
        .iter()
        .find(|(_, hit)| *hit == action)
        .unwrap_or_else(|| panic!("{action:?} is on screen"));
    (rect.x() + rect.width() / 2, rect.y() + rect.height() / 2)
}

/// Clicks `action` as drawn, with `modifiers` held, and draws again.
fn click_with(view: &mut FilesView, action: Action, modifiers: u32) {
    let (x, y) = center(view, action);
    view.on_pointer(PointerEvent::Motion { x, y });
    view.on_pointer(PointerEvent::Press { x, y, modifiers });
    view.on_pointer(PointerEvent::Release { x, y });
    draw(view);
}

fn click(view: &mut FilesView, action: Action) {
    click_with(view, action, 0);
}

/// Clicks the row of `name` with `modifiers` held.
fn click_row(view: &mut FilesView, name: &str, modifiers: u32) {
    let action = row(view, name);
    click_with(view, action, modifiers);
}

fn right_click(view: &mut FilesView, (x, y): (i32, i32)) {
    view.on_pointer(PointerEvent::Menu { x, y });
    draw(view);
}

fn key(view: &mut FilesView, key: u32, modifiers: u32) {
    view.on_key(key, true, modifiers);
    view.on_key(key, false, modifiers);
    draw(view);
}

/// Types `text` key by key on the US keyboard.
fn type_text(view: &mut FilesView, text: &str) {
    for typed in text.chars() {
        let (code, shift) = (1..128)
            .find_map(|code| {
                [false, true]
                    .into_iter()
                    .find(|&shift| evdev_char(code, shift) == Some(typed))
                    .map(|shift| (code, shift))
            })
            .expect("a key types it");
        key(view, code, if shift { SHIFT } else { 0 });
    }
}

/// The row of `name`, as a click target.
fn row(view: &FilesView, name: &str) -> Action {
    Action::Row(view.position(OsStr::new(name)).expect("shown"))
}

fn shown(view: &FilesView) -> Vec<&str> {
    view.shown
        .iter()
        .map(|&index| view.entries[index].label.as_str())
        .collect()
}

fn selected(view: &FilesView) -> Vec<String> {
    let mut names: Vec<String> = view
        .selected
        .iter()
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn menu_items(view: &FilesView) -> Vec<Item> {
    view.menu
        .as_ref()
        .expect("a menu is open")
        .lines
        .iter()
        .filter_map(|line| match line {
            Line::Item(item) => Some(*item),
            _ => None,
        })
        .collect()
}

fn touch(path: &Path, seconds_ago: u64) {
    let time = SystemTime::now() - Duration::from_secs(seconds_ago);
    File::open(path)
        .and_then(|file| file.set_modified(time))
        .expect("sets the time");
}

#[test]
fn folders_come_first_in_natural_order_and_headers_sort() {
    let home = Home::new();
    let mut view = home.view(&[
        "file 10.txt",
        "Reports/",
        "file 9.txt",
        "exports/",
        "b.png",
        ".profile",
    ]);
    assert_eq!(
        shown(&view),
        ["exports", "Reports", "b.png", "file 9.txt", "file 10.txt"]
    );
    touch(&home.files().join("file 10.txt"), 60);
    touch(&home.files().join("b.png"), 3600);
    touch(&home.files().join("file 9.txt"), 86_400);
    touch(&home.files().join("exports"), 7200);
    touch(&home.files().join("Reports"), 10);
    key(&mut view, KEY_F5, 0);
    click(&mut view, Action::Sort(Column::Modified));
    assert_eq!(
        shown(&view),
        ["Reports", "exports", "file 10.txt", "b.png", "file 9.txt"],
        "newest first, folders still first"
    );
    click(&mut view, Action::Sort(Column::Modified));
    assert_eq!(
        shown(&view),
        ["exports", "Reports", "file 9.txt", "b.png", "file 10.txt"]
    );
    click(&mut view, Action::Sort(Column::Name));
    assert_eq!(shown(&view)[2..], ["b.png", "file 9.txt", "file 10.txt"]);

    key(&mut view, KEY_H, CONTROL);
    assert!(shown(&view).contains(&".profile"), "Ctrl+H shows dotfiles");
    key(&mut view, KEY_H, CONTROL);
    assert!(!shown(&view).contains(&".profile"));
}

#[test]
fn keys_walk_the_list_into_folders_and_back() {
    let home = Home::new();
    let mut view = home.view(&["a/", "b/inner.txt", "c.txt"]);
    key(&mut view, KEY_DOWN, 0);
    key(&mut view, KEY_DOWN, SHIFT);
    assert_eq!(selected(&view), ["a", "b"]);
    key(&mut view, KEY_ENTER, 0);
    assert_eq!(
        view.dir,
        home.files().join("b"),
        "the cursor's folder opens"
    );
    assert_eq!(shown(&view), ["inner.txt"]);

    key(&mut view, KEY_BACKSPACE, 0);
    assert_eq!(view.dir, home.files());
    assert_eq!(selected(&view), ["b"], "the folder it left is selected");
    key(&mut view, KEY_LEFT, ALT);
    assert_eq!(view.dir, home.files().join("b"));
    key(&mut view, KEY_RIGHT, ALT);
    assert_eq!(view.dir, home.files());
    key(&mut view, KEY_UP, ALT);
    assert_eq!(view.dir, home.0, "up to the home");
    key(&mut view, KEY_UP, ALT);
    assert_eq!(view.dir, home.0, "never above it");
    assert_eq!(selected(&view), ["files"]);
}

#[test]
fn new_folders_and_renames_change_the_disk_but_never_overwrite() {
    let home = Home::new();
    let mut view = home.view(&["a.txt", "b.txt"]);
    click(&mut view, Action::NewFolder);
    type_text(&mut view, "Plans");
    key(&mut view, KEY_ENTER, 0);
    assert!(home.files().join("Plans").is_dir());
    assert!(!home.files().join("New folder").exists());
    assert_eq!(selected(&view), ["Plans"]);

    click_row(&mut view, "a.txt", 0);
    key(&mut view, KEY_F2, 0);
    type_text(&mut view, "b");
    key(&mut view, KEY_ENTER, 0);
    assert_eq!(view.notice.as_deref(), Some("\"b.txt\" already exists."));
    let read = |name: &str| std::fs::read_to_string(home.files().join(name)).expect("kept");
    assert!(read("a.txt").ends_with("a.txt"));
    assert!(read("b.txt").ends_with("b.txt"));
}

#[test]
fn copies_never_overwrite_moves_move_and_folders_never_paste_into_themselves() {
    let home = Home::new();
    let mut view = home.view(&["a.txt", "dest/"]);
    click_row(&mut view, "a.txt", 0);
    key(&mut view, KEY_C, CONTROL);
    key(&mut view, KEY_V, CONTROL);
    assert!(home.files().join("a 2.txt").is_file());
    assert_eq!(selected(&view), ["a 2.txt"], "the copy is selected");
    key(&mut view, KEY_C, CONTROL | SHIFT);
    let copied = view.take_clipboard().expect("paths copied");
    assert_eq!(copied, home.files().join("a 2.txt").to_string_lossy());

    click_row(&mut view, "a.txt", 0);
    key(&mut view, KEY_X, CONTROL);
    click_row(&mut view, "dest", 0);
    key(&mut view, KEY_ENTER, 0);
    key(&mut view, KEY_V, CONTROL);
    assert!(home.files().join("dest/a.txt").is_file());
    assert!(!home.files().join("a.txt").exists());
    assert!(view.clipboard.is_none(), "a cut pastes once");

    key(&mut view, KEY_BACKSPACE, 0);
    key(&mut view, KEY_C, CONTROL);
    key(&mut view, KEY_ENTER, 0);
    key(&mut view, KEY_V, CONTROL);
    assert_eq!(
        view.notice.as_deref(),
        Some("Can't paste a folder into itself.")
    );
    assert_eq!(shown(&view), ["a.txt"]);
}

#[test]
fn text_pastes_into_the_search_and_a_rename_and_files_paste_into_the_list() {
    let home = Home::new();
    let mut view = home.view(&["alpha.txt", "beta.md"]);
    click_row(&mut view, "alpha.txt", 0);
    key(&mut view, KEY_C, CONTROL);

    // In the search, Ctrl+V is left to the window, which pastes its text.
    key(&mut view, KEY_F, CONTROL);
    assert!(!view.on_key(KEY_V, true, CONTROL));
    assert!(view.on_paste("BET\n"));
    assert_eq!(view.search.text(), "BET");
    assert_eq!(shown(&view), ["beta.md"]);
    key(&mut view, KEY_ESC, 0);
    key(&mut view, KEY_ESC, 0);

    click_row(&mut view, "beta.md", 0);
    key(&mut view, KEY_F2, 0);
    assert!(!view.on_key(KEY_V, true, CONTROL));
    assert!(view.on_paste("gamma"));
    key(&mut view, KEY_ENTER, 0);
    assert!(home.files().join("gamma.md").is_file());
    assert!(!home.files().join("alpha 2.txt").exists(), "no file pasted");

    // In the list, Ctrl+V pastes the files copied, and text goes nowhere.
    key(&mut view, KEY_V, CONTROL);
    assert!(home.files().join("alpha 2.txt").is_file());
    assert!(!view.on_paste("text"));
}

#[test]
fn a_files_folder_not_made_yet_is_made_on_opening() {
    let home = Home::new();
    std::fs::remove_dir(home.files()).expect("no files folder");
    let mut view = home.view(&[]);
    assert!(home.files().is_dir());
    assert_eq!(view.notice, None);
    click(&mut view, Action::NewFolder);
    key(&mut view, KEY_ENTER, 0);
    assert!(home.files().join("New folder").is_dir());
}

#[test]
fn delete_asks_first() {
    let home = Home::new();
    let mut view = home.view(&["old.log"]);
    click_row(&mut view, "old.log", 0);
    key(&mut view, KEY_DELETE, 0);
    let menu = view.menu.as_ref().expect("asks");
    assert_eq!(
        menu.lines.first(),
        Some(&Line::Caption("Permanently delete \"old.log\"?".to_owned()))
    );
    key(&mut view, KEY_ESC, 0);
    assert!(home.files().join("old.log").exists(), "Esc keeps it");

    key(&mut view, KEY_DELETE, 0);
    key(&mut view, KEY_ENTER, 0);
    assert!(!home.files().join("old.log").exists(), "Enter deletes it");
    assert_eq!(
        view.empty_state().map(|(_, title, _)| title),
        Some("This folder is empty")
    );
}

#[test]
fn search_filters_as_it_is_typed() {
    let home = Home::new();
    let mut view = home.view(&["alpha.txt", "Beta.md", "alphabet/"]);
    key(&mut view, KEY_F, CONTROL);
    type_text(&mut view, "ALP");
    assert_eq!(shown(&view), ["alphabet", "alpha.txt"]);
    key(&mut view, KEY_ESC, 0);
    assert_eq!(shown(&view).len(), 3, "Esc clears it");

    click(&mut view, Action::SearchField);
    type_text(&mut view, "zzz");
    assert_eq!(shown(&view), Vec::<&str>::new());
    assert_eq!(
        view.empty_state().map(|(_, title, _)| title),
        Some("No matching files")
    );
    click(&mut view, Action::ClearSearch);
    assert_eq!(shown(&view).len(), 3);
}

#[test]
fn download_is_offered_for_one_file_in_files_and_menus_stay_in_the_window() {
    let home = Home::new();
    let mut view = home.view(&["report.pdf", "Reports/"]);
    std::fs::write(home.0.join("notes.txt"), "outside").expect("file");
    let menu_on = |view: &mut FilesView, name: &str| {
        let at = center(view, row(view, name));
        right_click(view, at);
        let items = menu_items(view);
        key(view, KEY_ESC, 0);
        items
    };
    assert!(menu_on(&mut view, "report.pdf").contains(&Item::Download));
    assert!(!menu_on(&mut view, "Reports").contains(&Item::Download));
    click_row(&mut view, "report.pdf", 0);
    click_row(&mut view, "Reports", CONTROL);
    let at = center(&view, row(&view, "report.pdf"));
    right_click(&mut view, at);
    assert!(!menu_items(&view).contains(&Item::Download), "two selected");
    assert!(!menu_items(&view).contains(&Item::Rename));
    key(&mut view, KEY_ESC, 0);

    click(&mut view, Action::Place(Place::Home));
    assert!(!menu_on(&mut view, "notes.txt").contains(&Item::Download));

    let (width, height) = super::super::WINDOW_SIZE;
    let (width, height) = (
        i32::try_from(width).expect("width"),
        i32::try_from(height).expect("height"),
    );
    right_click(&mut view, (width - 4, height - 40));
    let card = view
        .menu
        .as_ref()
        .and_then(|menu| menu.card)
        .expect("drawn");
    assert!(card.x() >= 8 && card.right() <= width - 8, "{card:?}");
    assert!(card.y() >= 8 && card.bottom() <= height - 8, "{card:?}");
}

#[test]
fn the_narrowest_window_keeps_its_bars_inside_the_sheet() {
    let home = Home::new();
    let mut view = home.view(&["a.txt", "b/"]);
    click_row(&mut view, "b", 0);
    key(&mut view, KEY_ENTER, 0);
    key(&mut view, KEY_BACKSPACE, 0);
    let (width, height) = FilesView::MIN_SIZE;
    draw_at(
        &mut view,
        (
            u32::try_from(width).expect("width"),
            u32::try_from(height).expect("height"),
        ),
    );
    let sheet = pane::sheet((width, height), true);
    let mut sorts = Vec::new();
    for &(rect, action) in &view.hits {
        if let Action::Sort(column) = action {
            sorts.push(column);
        }
        let bar = !matches!(
            action,
            Action::Place(_) | Action::Row(_) | Action::Background
        );
        if bar {
            assert!(
                rect.x() >= sheet.x() && rect.right() <= sheet.right(),
                "{action:?} at {rect:?}"
            );
        }
    }
    assert_eq!(sorts, [Column::Name, Column::Modified, Column::Size]);
    for action in [
        Action::Back,
        Action::Up,
        Action::NewFolder,
        Action::SearchField,
    ] {
        center(&view, action);
    }
}

#[test]
fn files_dropped_on_a_folder_move_into_it() {
    let home = Home::new();
    let mut view = home.view(&["Inbox/"]);
    let dropped = home.0.join("upload.png");
    std::fs::write(&dropped, "png").expect("file");
    let (x, y) = center(&view, row(&view, "Inbox"));
    assert!(view.on_drop(x, y, vec![dropped.clone()]));
    assert!(home.files().join("Inbox/upload.png").is_file());
    assert!(!dropped.exists());
}

#[test]
fn select_all_then_delete_and_external_delete_during_rename_behave_cleanly() {
    let home = Home::new();
    let mut view = home.view(&["one.txt", "two.txt"]);
    // Without moving the cursor first, Ctrl+A followed by Delete must still ask.
    assert_eq!(view.cursor, None);
    key(&mut view, KEY_A, CONTROL);
    key(&mut view, KEY_DELETE, 0);
    assert!(view.menu.is_some(), "confirmation opens after Ctrl+A");
    key(&mut view, KEY_ESC, 0);

    // If the file being renamed disappears externally before focus returns,
    // rename mode clears instead of trapping keyboard input.
    click_row(&mut view, "one.txt", 0);
    key(&mut view, KEY_F2, 0);
    assert!(view.rename.is_some());
    std::fs::remove_file(home.files().join("one.txt")).expect("removes externally");
    view.on_focus(true);
    assert!(view.rename.is_none(), "rename cleared on missing file");
}
