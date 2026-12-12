use std::fs::File;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use hotseat_proto::{ColorScheme, Theme, Viewport};

use super::*;
use crate::shell::TextRenderer;
use crate::ui::icons::AppIcon;
use crate::ui::tokens::DOUBLE_CLICK_SLOP;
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
        std::fs::create_dir_all(root.join("Documents")).expect("documents");
        for folder in ["Desktop", "Documents", "Downloads"] {
            std::fs::create_dir_all(Self::skeleton(&root).join(folder)).expect("skeleton");
        }
        Self(root)
    }

    /// The home skeleton its own folders come from, beside it.
    fn skeleton(root: &Path) -> PathBuf {
        root.with_extension("skel")
    }

    /// Its Documents, where Files opens.
    fn files(&self) -> PathBuf {
        self.0.join("Documents")
    }

    /// What is in its Trash.
    fn trashed(&self) -> PathBuf {
        trash::files_dir(&self.0)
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
            locked: crate::shell::LockedTheme::default(),
            viewport: Viewport::default(),
            xwayland_active: false,
            files_dir: self.0.clone(),
            apps_count: 3,
            browser: "/usr/bin/chromium".to_owned(),
            version: "0.0.0".to_owned(),
        };
        let mut view = FilesView::new(info, self.0.clone())
            .with_home_skeleton(&Self::skeleton(&self.0))
            .with_quick_look(self.0.join(preview_app::SOCKET));
        draw(&mut view);
        view
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(Self::skeleton(&self.0));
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

/// The clipboard the views of one test share, as their windows share the
/// compositor's: what one copies, every one pastes.
#[derive(Default)]
struct Board(Option<Copied>);

impl Board {
    /// Does what `view` asks of its window, and draws it again: the files
    /// it drags out of the window.
    fn serve(&mut self, view: &mut FilesView) -> Vec<Vec<PathBuf>> {
        let mut drags = Vec::new();
        while let Some(request) = view.take_request() {
            match request {
                Request::Copy(copied) => {
                    let files = matches!(copied, Copied::Files { .. });
                    self.0 = Some(copied);
                    view.on_clipboard(files, true);
                }
                Request::Paste => self.paste(view),
                Request::ClearClipboard => {
                    self.0 = None;
                    view.on_clipboard(false, false);
                }
                Request::Drag(paths) => drags.push(paths),
                Request::Redraw | Request::Close => {}
            }
        }
        draw(view);
        drags
    }

    /// Pastes into `view` what the board holds.
    fn paste(&self, view: &mut FilesView) {
        match self.0.clone() {
            Some(Copied::Files { cut, paths }) => view.on_paste_files(cut, paths),
            Some(Copied::Text(text)) => view.on_paste(&text),
            None => false,
        };
    }

    /// Tells `view`, which didn't copy it, what the board holds.
    fn show(&self, view: &mut FilesView) {
        view.on_clipboard(matches!(self.0, Some(Copied::Files { .. })), false);
        draw(view);
    }

    /// Presses `key` in `view` as its window does: Ctrl+V the view leaves
    /// pastes.
    fn key(&mut self, view: &mut FilesView, key: u32, modifiers: u32) {
        let took = view.on_key(key, true, modifiers);
        view.on_key(key, false, modifiers);
        if !took && key == KEY_V && modifiers & CONTROL != 0 {
            self.paste(view);
        }
        self.serve(view);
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
    assert_eq!(selected(&view), ["Documents"]);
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
    let mut board = Board::default();
    let mut view = home.view(&["a.txt", "dest/"]);
    click_row(&mut view, "a.txt", 0);
    board.key(&mut view, KEY_C, CONTROL);
    board.key(&mut view, KEY_V, CONTROL);
    assert!(home.files().join("a 2.txt").is_file());
    assert_eq!(selected(&view), ["a 2.txt"], "the copy is selected");
    board.key(&mut view, KEY_C, CONTROL | SHIFT);
    let path = home.files().join("a 2.txt").to_string_lossy().into_owned();
    assert_eq!(board.0, Some(Copied::Text(path)), "the path, as text");

    click_row(&mut view, "a.txt", 0);
    board.key(&mut view, KEY_X, CONTROL);
    click_row(&mut view, "dest", 0);
    key(&mut view, KEY_ENTER, 0);
    board.key(&mut view, KEY_V, CONTROL);
    assert!(home.files().join("dest/a.txt").is_file());
    assert!(!home.files().join("a.txt").exists());
    assert_eq!(board.0, None, "a cut pastes once");
    assert_eq!(view.clipboard, Clipboard::NoFiles);

    key(&mut view, KEY_BACKSPACE, 0);
    board.key(&mut view, KEY_C, CONTROL);
    key(&mut view, KEY_ENTER, 0);
    board.key(&mut view, KEY_V, CONTROL);
    assert_eq!(
        view.notice.as_deref(),
        Some("Can't put a folder into itself.")
    );
    assert_eq!(shown(&view), ["a.txt"]);
}

#[test]
fn text_pastes_into_the_search_and_a_rename_and_files_paste_into_the_list() {
    let home = Home::new();
    let mut board = Board::default();
    let mut view = home.view(&["alpha.txt", "beta.md"]);
    click_row(&mut view, "alpha.txt", 0);
    board.key(&mut view, KEY_C, CONTROL);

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
    board.key(&mut view, KEY_V, CONTROL);
    assert!(home.files().join("alpha 2.txt").is_file());
    assert!(!view.on_paste("text"));

    // Files pasted in a field paste as their paths.
    key(&mut view, KEY_F, CONTROL);
    board.key(&mut view, KEY_V, CONTROL);
    assert_eq!(
        view.search.text(),
        home.files().join("alpha.txt").to_string_lossy()
    );
}

#[test]
fn files_cut_in_one_window_paste_in_another_and_fade_until_the_clipboard_moves_on() {
    let home = Home::new();
    let mut board = Board::default();
    let mut from = home.view(&["a.txt", "b.txt", "Inbox/"]);
    let mut to = home.view(&[]);
    to.go(home.files().join("Inbox"), History::Push);
    draw(&mut to);
    let faded = |view: &FilesView, name: &str| view.clipboard.is_cut(&view.dir.join(name));

    let background = center(&to, Action::Background);
    right_click(&mut to, background);
    assert!(!menu_items(&to).contains(&Item::Paste), "nothing to paste");
    key(&mut to, KEY_ESC, 0);

    click_row(&mut from, "a.txt", 0);
    click_row(&mut from, "b.txt", CONTROL);
    board.key(&mut from, KEY_X, CONTROL);
    assert!(faded(&from, "a.txt") && faded(&from, "b.txt"));
    let cut = vec![home.files().join("a.txt"), home.files().join("b.txt")];
    assert_eq!(
        board.0,
        Some(Copied::Files {
            cut: true,
            paths: cut
        })
    );

    board.show(&mut to);
    right_click(&mut to, background);
    assert!(menu_items(&to).contains(&Item::Paste));
    let paste = menu_line(&to, Item::Paste);
    click(&mut to, paste);
    board.serve(&mut to);
    assert!(home.files().join("Inbox/a.txt").is_file());
    assert!(home.files().join("Inbox/b.txt").is_file());
    assert!(!home.files().join("a.txt").exists());
    assert_eq!(board.0, None, "a cut paste empties the clipboard");

    // The window that cut hears its cut is gone: nothing fades.
    board.show(&mut from);
    assert_eq!(from.clipboard, Clipboard::NoFiles);

    // A copy pastes as often as asked.
    click_row(&mut to, "a.txt", 0);
    board.key(&mut to, KEY_C, CONTROL);
    assert!(!faded(&to, "a.txt"), "a copy never fades");
    board.show(&mut from);
    board.key(&mut from, KEY_V, CONTROL);
    board.key(&mut from, KEY_V, CONTROL);
    assert!(home.files().join("a.txt").is_file());
    assert!(home.files().join("a 2.txt").is_file());
    assert!(home.files().join("Inbox/a.txt").is_file());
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
fn shift_delete_deletes_for_good_at_once() {
    let home = Home::new();
    let mut view = home.view(&["old.log"]);
    click_row(&mut view, "old.log", 0);
    key(&mut view, KEY_DELETE, SHIFT);
    assert!(view.menu.is_none(), "no question");
    assert!(!home.files().join("old.log").exists());
    assert!(trash::is_empty(&home.0), "gone for good");
    assert_eq!(
        view.empty_state().map(|(_, title, _)| title),
        Some("This folder is empty")
    );
}

#[test]
fn a_shortcut_shows_as_its_app_and_opens_through_the_desktop() {
    let home = Home::new();
    let entry = "[Desktop Entry]\nType=Application\nName=Calculator\nExec=gnome-calculator\n";
    std::fs::write(home.files().join("calc.desktop"), entry).expect("writes");
    std::fs::write(home.files().join("broken.desktop"), "not an entry").expect("writes");
    let (client, asked, desktop) = desktop(&home, &[]);
    let mut view = home.view(&["Banana.txt"]).with_client(client);
    // The Name sort and the search go by the app's name.
    assert_eq!(shown(&view), ["Banana.txt", "broken.desktop", "Calculator"]);
    let calc = view.entry(OsStr::new("calc.desktop")).expect("listed");
    assert_eq!(calc.type_label, "Application");
    assert!(
        matches!(calc.icon, Some(AppIcon::Other { .. })),
        "its app's icon"
    );
    let broken = view.entry(OsStr::new("broken.desktop")).expect("listed");
    assert_eq!(
        (broken.type_label.as_str(), &broken.icon),
        ("DESKTOP file", &None)
    );
    key(&mut view, KEY_F, CONTROL);
    type_text(&mut view, "calc");
    assert_eq!(shown(&view), ["Calculator"]);
    key(&mut view, KEY_ESC, 0);

    // Enter opens it through the desktop, which starts its app.
    click_row(&mut view, "calc.desktop", 0);
    key(&mut view, KEY_ENTER, 0);
    assert_eq!(
        asked.try_recv(),
        Ok(ShellRequest::Open {
            path: home.files().join("calc.desktop"),
            app_id: None,
        })
    );
    // A rename edits the file's own name.
    key(&mut view, KEY_F2, 0);
    let rename = view.rename.as_ref().expect("renaming");
    assert_eq!(rename.field.text(), "calc.desktop");
    assert_eq!(rename.field.selection(), 0..4);
    key(&mut view, KEY_ESC, 0);

    // Trashed, it is still its app.
    key(&mut view, KEY_DELETE, 0);
    click(&mut view, Action::Place(Place::Trash));
    let calc = view.entry(OsStr::new("calc.desktop")).expect("trashed");
    assert_eq!(calc.label, "Calculator");
    assert!(matches!(calc.icon, Some(AppIcon::Other { .. })));

    drop(view);
    desktop.join().expect("the desktop ran");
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
    assert!(
        menu_on(&mut view, "notes.txt").contains(&Item::Download),
        "the home is where the Seat's files are"
    );
    std::fs::write(home.0.join(".env"), "secret").expect("file");
    view.refresh();
    key(&mut view, KEY_H, CONTROL);
    draw(&mut view);
    assert!(
        !menu_on(&mut view, ".env").contains(&Item::Download),
        "a hidden file never leaves the Seat"
    );
    key(&mut view, KEY_H, CONTROL);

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
    assert!(view.on_drop(x, y, vec![dropped.clone()], DropAction::Move));
    assert!(home.files().join("Inbox/upload.png").is_file());
    assert!(!dropped.exists());
}

#[test]
fn files_dropped_as_a_copy_are_copied_and_the_originals_stay() {
    let home = Home::new();
    let mut view = home.view(&["Inbox/"]);
    let dropped = home.0.join("upload.png");
    std::fs::write(&dropped, "png").expect("file");
    let (x, y) = center(&view, row(&view, "Inbox"));
    assert!(view.on_drop(x, y, vec![dropped.clone()], DropAction::Copy));
    assert_eq!(
        std::fs::read(home.files().join("Inbox/upload.png")).expect("copied"),
        b"png"
    );
    assert_eq!(std::fs::read(&dropped).expect("still there"), b"png");

    // The Trash takes no copies, and a drop refused or failed says so.
    let trash = center(&view, Action::Place(Place::Trash));
    assert!(!view.on_drop(trash.0, trash.1, vec![dropped.clone()], DropAction::Copy));
    assert!(dropped.is_file());
    let gone = home.0.join("gone.png");
    assert!(!view.on_drop(x, y, vec![gone], DropAction::Copy));
    assert!(view.notice.is_some());
}

#[test]
fn select_all_then_delete_and_external_delete_during_rename_behave_cleanly() {
    let home = Home::new();
    let mut view = home.view(&["one.txt", "two.txt"]);
    // Without moving the cursor first, Ctrl+A followed by Shift+Delete
    // deletes them all.
    assert_eq!(view.cursor, None);
    key(&mut view, KEY_A, CONTROL);
    key(&mut view, KEY_DELETE, SHIFT);
    assert!(view.menu.is_none());
    assert!(!home.files().join("one.txt").exists());
    assert!(!home.files().join("two.txt").exists());

    // If the file being renamed disappears externally before focus returns,
    // rename mode clears instead of trapping keyboard input.
    let home = Home::new();
    let mut view = home.view(&["one.txt"]);
    click_row(&mut view, "one.txt", 0);
    key(&mut view, KEY_F2, 0);
    assert!(view.rename.is_some());
    std::fs::remove_file(home.files().join("one.txt")).expect("removes externally");
    view.on_focus(true);
    assert!(view.rename.is_none(), "rename cleared on missing file");
}

/// A desktop on a socket in `home` that says `apps` open any file, its
/// default first, answers anything else with its state, and sends each
/// request it was asked but the apps on `asked`; it stops once Files
/// closes its connection.
fn desktop(
    home: &Home,
    apps: &[&str],
) -> (
    ShellClient,
    std::sync::mpsc::Receiver<ShellRequest>,
    std::thread::JoinHandle<()>,
) {
    use std::io::{BufRead, BufReader, Write};

    use crate::shell_ipc::ShellResponse;

    let path = home.0.join("shell.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).expect("binds");
    let handlers: Vec<FileHandler> = apps
        .iter()
        .map(|name| FileHandler {
            id: name.to_lowercase(),
            name: (*name).to_owned(),
        })
        .collect();
    let info = ShellInfo {
        theme: Theme::Mode(ColorScheme::Light),
        scheme: ColorScheme::Light,
        locked: crate::shell::LockedTheme::default(),
        viewport: Viewport::default(),
        xwayland_active: false,
        files_dir: home.files(),
        apps_count: 3,
        browser: String::new(),
        version: "0.0.0".to_owned(),
    };
    let (send, asked) = std::sync::mpsc::channel();
    let desktop = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accepts");
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        while reader.read_line(&mut line).expect("reads") > 0 {
            let request: ShellRequest = serde_json::from_str(&line).expect("a request");
            line.clear();
            let response = if matches!(request, ShellRequest::Handlers { .. }) {
                ShellResponse::Handlers(handlers.clone())
            } else {
                send.send(request).expect("the test listens");
                ShellResponse::Info(info.clone())
            };
            let mut answer = serde_json::to_vec(&response).expect("json");
            answer.push(b'\n');
            reader.get_mut().write_all(&answer).expect("answers");
        }
    });
    let client = ShellClient::connect(&path).expect("connects");
    (client, asked, desktop)
}

/// The line of the open menu's item `item`, as a click target.
fn menu_line(view: &FilesView, item: Item) -> Action {
    let menu = view.menu.as_ref().expect("a menu is open");
    let line = menu.lines.iter().position(|line| *line == Line::Item(item));
    Action::Menu(line.expect("in the menu"))
}

/// Moves the pointer onto `action` as drawn, and draws again.
fn hover(view: &mut FilesView, action: Action) {
    let (x, y) = center(view, action);
    view.on_pointer(PointerEvent::Motion { x, y });
    draw(view);
}

/// Moves the pointer onto the open menu's item `item`, and draws again.
fn hover_item(view: &mut FilesView, item: Item) {
    let line = menu_line(view, item);
    hover(view, line);
}

/// The open menu's `Open with` submenu.
fn open_with(view: &FilesView) -> &OpenWith {
    let menu = view.menu.as_ref().expect("a menu is open");
    menu.open_with.as_ref().expect("an Open with submenu")
}

/// A file's menu offers the apps that open it in an `Open with` submenu,
/// shown while the pointer is on its item or on it; an app chosen there
/// opens the file once, and `Change default…` picks the file's default in
/// place, which the desktop is asked to keep.
#[test]
fn a_files_apps_open_it_from_a_submenu_that_also_changes_its_default() {
    let home = Home::new();
    let (client, asked, desktop) = desktop(&home, &["Editor", "Viewer", "Chromium"]);
    let mut view = home.view(&["notes.md", "Reports/"]).with_client(client);
    let notes = home.files().join("notes.md");

    let at = center(&view, row(&view, "Reports"));
    right_click(&mut view, at);
    assert!(!menu_items(&view).contains(&Item::OpenWith), "a folder");
    key(&mut view, KEY_ESC, 0);

    let at = center(&view, row(&view, "notes.md"));
    right_click(&mut view, at);
    let items = menu_items(&view);
    assert_eq!(items.get(..2), Some(&[Item::Open, Item::OpenWith][..]));
    assert!(!open_with(&view).is_open(), "shut until pointed at");
    hover_item(&mut view, Item::OpenWith);
    assert!(open_with(&view).is_open());
    let menu = view.menu.as_ref().expect("a menu");
    let (card, submenu) = (menu.card.expect("drawn"), menu.submenu.expect("drawn"));
    // Beside it, overlapping its edge on whichever side has room.
    let overlaps = |edge: i32| submenu.x() < edge && submenu.right() > edge;
    assert!(
        overlaps(card.right()) || overlaps(card.x()),
        "{card:?} {submenu:?}"
    );
    // On the submenu it stays open; on another item it shuts.
    hover(&mut view, Action::Submenu(1));
    assert_eq!(open_with(&view).hovered(), Some(1));
    hover_item(&mut view, Item::Copy);
    assert!(!open_with(&view).is_open());

    // An app chosen opens the file once with it, and both close.
    hover_item(&mut view, Item::OpenWith);
    click(&mut view, Action::Submenu(1));
    assert_eq!(
        asked.try_recv(),
        Ok(ShellRequest::Open {
            path: notes.clone(),
            app_id: Some("viewer".to_owned()),
        })
    );
    assert!(view.menu.is_none());

    // `Change default…` turns it into the pick, in place.
    right_click(&mut view, at);
    hover_item(&mut view, Item::OpenWith);
    click(&mut view, Action::Submenu(4));
    assert!(open_with(&view).is_picking() && view.menu.is_some());
    click(&mut view, Action::Submenu(3));
    assert_eq!(
        asked.try_recv(),
        Ok(ShellRequest::SetDefaultHandler {
            path: notes.clone(),
            app_id: "chromium".to_owned(),
        })
    );
    assert!(view.menu.is_none() && view.notice.is_none());

    // The keys: the right arrow opens it on `Open with`, the arrows walk
    // it, the left arrow shuts it and `Escape` closes the menu.
    right_click(&mut view, at);
    key(&mut view, KEY_DOWN, 0);
    key(&mut view, KEY_DOWN, 0);
    assert!(!open_with(&view).is_open(), "lit, not open");
    key(&mut view, KEY_RIGHT, 0);
    assert_eq!(open_with(&view).hovered(), Some(0));
    key(&mut view, KEY_DOWN, 0);
    key(&mut view, KEY_LEFT, 0);
    assert!(!open_with(&view).is_open());
    key(&mut view, KEY_ENTER, 0);
    assert!(open_with(&view).is_focused(), "Enter opens it too");
    key(&mut view, KEY_DOWN, 0);
    key(&mut view, KEY_ENTER, 0);
    assert_eq!(
        asked.try_recv(),
        Ok(ShellRequest::Open {
            path: notes,
            app_id: Some("viewer".to_owned()),
        })
    );
    right_click(&mut view, at);
    key(&mut view, KEY_DOWN, 0);
    key(&mut view, KEY_DOWN, 0);
    key(&mut view, KEY_RIGHT, 0);
    key(&mut view, KEY_ESC, 0);
    assert!(view.menu.is_none());

    drop(view);
    desktop.join().expect("the desktop ran");
    assert!(asked.try_recv().is_err(), "nothing else was asked");
}

/// In a window too narrow for the submenu beside the menu, it covers the
/// menu's lines; pointing at or clicking its caption, divider or padding
/// over one of them keeps it open and never runs the line beneath.
#[test]
fn a_submenu_over_the_menu_takes_the_pointer_from_the_lines_beneath() {
    let home = Home::new();
    let (client, asked, desktop) = desktop(&home, &["Editor", "Viewer", "Chromium"]);
    let mut view = home.view(&["notes.md"]).with_client(client);
    // The helpers draw at the usual size; each step is drawn narrow again.
    let (_, height) = super::super::WINDOW_SIZE;
    draw_at(&mut view, (360, height));
    let at = center(&view, row(&view, "notes.md"));
    right_click(&mut view, at);
    draw_at(&mut view, (360, height));
    hover_item(&mut view, Item::OpenWith);
    draw_at(&mut view, (360, height));
    let menu = view.menu.as_ref().expect("a menu");
    let (lines, submenu) = (menu.lines.clone(), menu.submenu.expect("drawn"));
    // A point of the submenu off its items, over one of the menu's lines.
    let over = (submenu.y()..submenu.bottom())
        .flat_map(|y| (submenu.x()..submenu.right()).map(move |x| (x, y)))
        .find(|&(x, y)| matches!(view.hit_at(x, y), Some(Action::Menu(_))))
        .expect("the submenu covers a line of the menu");

    let (x, y) = over;
    view.on_pointer(PointerEvent::Motion { x, y });
    draw_at(&mut view, (360, height));
    assert!(open_with(&view).is_open(), "pointing at it keeps it open");
    view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
    view.on_pointer(PointerEvent::Release { x, y });
    draw_at(&mut view, (360, height));
    let menu = view.menu.as_ref().expect("clicking it keeps the menu");
    assert_eq!(menu.lines, lines, "no line beneath ran");
    assert!(open_with(&view).is_open());
    assert!(home.files().join("notes.md").exists());

    drop(view);
    desktop.join().expect("the desktop ran");
    assert!(asked.try_recv().is_err(), "nothing was asked");
}

/// Drags the row of `from` to `to` as drawn, past the threshold, and
/// drops it there.
fn drag(view: &mut FilesView, from: &str, to: Action) {
    let (to_x, to_y) = start_drag(view, from, to);
    view.on_pointer(PointerEvent::Release { x: to_x, y: to_y });
    draw(view);
}

/// Drags the row of `from` over `to` as drawn, past the threshold, and
/// draws again; where it is.
fn start_drag(view: &mut FilesView, from: &str, to: Action) -> (i32, i32) {
    let (x, y) = center(view, row(view, from));
    let (to_x, to_y) = center(view, to);
    // Long after any click before it, so never a double click.
    view.last_press = None;
    view.on_pointer(PointerEvent::Motion { x, y });
    view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
    view.on_pointer(PointerEvent::Motion { x: x + 2, y });
    assert!(
        view.drag.as_ref().is_some_and(|drag| !drag.moving),
        "not yet"
    );
    assert!(
        view.on_pointer(PointerEvent::Motion { x: x + 40, y }),
        "a drag"
    );
    view.on_pointer(PointerEvent::Motion { x: to_x, y: to_y });
    draw(view);
    (to_x, to_y)
}

#[test]
fn delete_moves_to_the_trash_at_once_and_ctrl_z_restores() {
    let home = Home::new();
    let mut view = home.view(&["old.log", "keep.txt"]);
    click_row(&mut view, "old.log", 0);
    key(&mut view, KEY_DELETE, 0);
    assert!(view.menu.is_none(), "no question: the Trash keeps it");
    assert!(!home.files().join("old.log").exists());
    assert!(home.trashed().join("old.log").is_file());
    assert_eq!(shown(&view), ["keep.txt"]);

    key(&mut view, KEY_Z, CONTROL);
    assert!(home.files().join("old.log").is_file());
    assert!(trash::is_empty(&home.0));
    assert_eq!(selected(&view), ["old.log"], "back, and selected");
    key(&mut view, KEY_Z, CONTROL);
    assert_eq!(view.notice, None, "nothing more to take back");
}

#[test]
fn the_sidebars_trash_opens_and_empties_from_its_menu() {
    let home = Home::new();
    let mut view = home.view(&["a.txt", "b.md"]);
    let trash = center(&view, Action::Place(Place::Trash));
    right_click(&mut view, trash);
    assert_eq!(menu_items(&view), [Item::OpenTrash], "nothing to empty");
    let open = menu_line(&view, Item::OpenTrash);
    click(&mut view, open);
    assert!(view.in_trash());

    click(&mut view, Action::Place(Place::Favorite(2)));
    click_row(&mut view, "a.txt", 0);
    key(&mut view, KEY_DELETE, 0);
    right_click(&mut view, trash);
    assert_eq!(menu_items(&view), [Item::OpenTrash, Item::EmptyTrash]);
    let empty = menu_line(&view, Item::EmptyTrash);
    click(&mut view, empty);
    assert_eq!(menu_items(&view), [Item::ConfirmEmptyTrash, Item::Cancel]);
    key(&mut view, KEY_ENTER, 0);
    assert!(trash::is_empty(&home.0));
    assert!(!view.in_trash(), "the folder shown stays");
    assert_eq!(shown(&view), ["b.md"]);
}

#[test]
fn the_trash_lists_restores_deletes_and_empties() {
    let home = Home::new();
    let mut view = home.view(&["a.txt", "Reports/q1.pdf", "b.md"]);
    for name in ["a.txt", "Reports", "b.md"] {
        click_row(&mut view, name, 0);
        key(&mut view, KEY_DELETE, 0);
    }
    click(&mut view, Action::Place(Place::Trash));
    assert!(view.in_trash());
    assert_eq!(
        view.selected_place(),
        Some(Place::Trash),
        "the Trash is lit"
    );
    assert_eq!(shown(&view), ["Reports", "a.txt", "b.md"]);
    assert_eq!(
        view.crumbs(),
        [(home.trashed(), "Trash".to_owned())],
        "the Trash alone"
    );

    let at = center(&view, row(&view, "a.txt"));
    right_click(&mut view, at);
    assert_eq!(menu_items(&view), [Item::Restore, Item::DeletePermanently]);
    let restore = menu_line(&view, Item::Restore);
    click(&mut view, restore);
    assert!(home.files().join("a.txt").is_file(), "restored");
    assert_eq!(shown(&view), ["Reports", "b.md"]);

    // Nothing in the Trash opens, renames, pastes or drags.
    click_row(&mut view, "Reports", 0);
    key(&mut view, KEY_ENTER, 0);
    key(&mut view, KEY_F2, 0);
    assert!(view.in_trash() && view.rename.is_none());
    // Delete there deletes for good, at once.
    key(&mut view, KEY_DELETE, 0);
    assert!(view.menu.is_none(), "no question");
    assert_eq!(shown(&view), ["b.md"]);
    assert!(!home.trashed().join("Reports").exists());

    click(&mut view, Action::EmptyTrash);
    assert_eq!(menu_items(&view), [Item::ConfirmEmptyTrash, Item::Cancel]);
    key(&mut view, KEY_ESC, 0);
    assert_eq!(shown(&view), ["b.md"], "Esc keeps it");
    click(&mut view, Action::EmptyTrash);
    key(&mut view, KEY_ENTER, 0);
    assert!(trash::is_empty(&home.0));
    assert_eq!(
        view.empty_state().map(|(_, title, _)| title),
        Some("Trash is empty")
    );
    assert!(
        !view.hits.iter().any(|(_, hit)| *hit == Action::EmptyTrash),
        "nothing left to empty"
    );
}

#[test]
fn dragged_rows_move_onto_folders_breadcrumbs_and_the_trash() {
    let home = Home::new();
    let mut view = home.view(&["a.txt", "b.txt", "c.txt", "Inbox/", "Sub/deep/"]);
    click_row(&mut view, "a.txt", 0);
    click_row(&mut view, "b.txt", CONTROL);
    // A press that never drags selects its row alone.
    let (x, y) = center(&view, row(&view, "a.txt"));
    view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
    assert_eq!(selected(&view), ["a.txt", "b.txt"], "kept for a drag");
    view.on_pointer(PointerEvent::Release { x, y });
    assert_eq!(selected(&view), ["a.txt"]);

    click_row(&mut view, "b.txt", CONTROL);
    let to = row(&view, "Inbox");
    drag(&mut view, "b.txt", to);
    assert!(home.files().join("Inbox/a.txt").is_file());
    assert!(home.files().join("Inbox/b.txt").is_file());
    assert_eq!(shown(&view), ["Inbox", "Sub", "c.txt"]);

    // Onto a file, or the folder itself, nothing moves.
    let to = row(&view, "c.txt");
    drag(&mut view, "Inbox", to);
    let to = row(&view, "Inbox");
    drag(&mut view, "Inbox", to);
    assert_eq!(shown(&view), ["Inbox", "Sub", "c.txt"]);

    // Up a breadcrumb, from a folder in it.
    click_row(&mut view, "Sub", 0);
    key(&mut view, KEY_ENTER, 0);
    drag(&mut view, "deep", Action::Crumb(1));
    assert!(home.files().join("deep").is_dir());
    assert_eq!(shown(&view), Vec::<&str>::new());
    key(&mut view, KEY_BACKSPACE, 0);

    drag(&mut view, "c.txt", Action::Place(Place::Trash));
    assert!(home.trashed().join("c.txt").is_file());

    // Each takes back in turn.
    key(&mut view, KEY_Z, CONTROL);
    assert!(home.files().join("c.txt").is_file());
    key(&mut view, KEY_Z, CONTROL);
    assert!(home.files().join("Sub/deep").is_dir());
    key(&mut view, KEY_Z, CONTROL);
    assert!(home.files().join("a.txt").is_file() && home.files().join("b.txt").is_file());
    assert!(!home.files().join("Inbox/a.txt").exists());
}

#[test]
fn ctrl_z_takes_back_a_rename_and_keeps_the_last_twenty_changes() {
    let home = Home::new();
    let names: Vec<String> = (0..22).map(|index| format!("f{index:02}.txt")).collect();
    let made: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut view = home.view(&made);
    click_row(&mut view, "f00.txt", 0);
    key(&mut view, KEY_F2, 0);
    type_text(&mut view, "renamed");
    key(&mut view, KEY_ENTER, 0);
    assert!(home.files().join("renamed.txt").is_file());
    key(&mut view, KEY_Z, CONTROL);
    assert!(home.files().join("f00.txt").is_file() && !home.files().join("renamed.txt").exists());

    for name in &names {
        click_row(&mut view, name, 0);
        key(&mut view, KEY_DELETE, 0);
    }
    assert_eq!(shown(&view), Vec::<&str>::new());
    for _ in 0..names.len() {
        key(&mut view, KEY_Z, CONTROL);
    }
    assert_eq!(shown(&view).len(), UNDO_DEPTH, "the last twenty came back");
    assert!(home.trashed().join("f00.txt").exists() && home.trashed().join("f01.txt").exists());
}

#[test]
fn ctrl_z_skips_what_left_the_trash_for_good_and_takes_back_what_came_before() {
    let home = Home::new();
    let mut view = home.view(&["a.txt", "b.txt", "c.txt", "x.txt", "Inbox/"]);
    let to = row(&view, "Inbox");
    drag(&mut view, "a.txt", to);
    click_row(&mut view, "x.txt", 0);
    key(&mut view, KEY_F2, 0);
    type_text(&mut view, "y");
    key(&mut view, KEY_ENTER, 0);
    for name in ["b.txt", "c.txt"] {
        click_row(&mut view, name, 0);
        key(&mut view, KEY_DELETE, 0);
    }

    click(&mut view, Action::Place(Place::Trash));
    click_row(&mut view, "c.txt", 0);
    key(&mut view, KEY_DELETE, 0);
    key(&mut view, KEY_ENTER, 0);
    assert_eq!(shown(&view), ["b.txt"]);
    assert_eq!(view.undo.len(), 3, "c.txt's move to the Trash forgotten");
    click(&mut view, Action::EmptyTrash);
    key(&mut view, KEY_ENTER, 0);
    assert_eq!(view.undo.len(), 2, "and b.txt's");

    key(&mut view, KEY_Z, CONTROL);
    assert_eq!(view.notice, None);
    assert!(home.files().join("x.txt").is_file() && !home.files().join("y.txt").exists());
    key(&mut view, KEY_Z, CONTROL);
    assert_eq!(view.notice, None);
    assert!(home.files().join("a.txt").is_file() && !home.files().join("Inbox/a.txt").exists());
}

#[test]
fn a_drag_ends_when_the_pointer_leaves_or_escape_is_pressed() {
    let home = Home::new();
    let mut view = home.view(&["a.txt", "Inbox/"]);
    let inbox = row(&view, "Inbox");
    start_drag(&mut view, "a.txt", inbox);
    assert!(view.on_pointer(PointerEvent::Leave), "the ring goes");
    assert!(view.drag.is_none());
    click(&mut view, inbox);
    start_drag(&mut view, "a.txt", inbox);
    key(&mut view, KEY_ESC, 0);
    assert!(view.drag.is_none());
    assert_eq!(selected(&view), ["a.txt"], "Esc ends the drag first");
    let (x, y) = center(&view, inbox);
    view.on_pointer(PointerEvent::Release { x, y });
    assert!(home.files().join("a.txt").is_file(), "never dropped");
    assert!(!home.files().join("Inbox/a.txt").exists());
}

#[test]
fn the_homes_own_folders_are_never_cut_renamed_or_thrown_away() {
    let home = Home::new();
    let mut view = home.view(&["a.txt"]);
    std::fs::create_dir_all(home.0.join("Desktop")).expect("desktop");
    std::fs::create_dir_all(home.0.join("Projects")).expect("projects");
    click(&mut view, Action::Place(Place::Home));
    let menu_on = |view: &mut FilesView, name: &str| {
        let at = center(view, row(view, name));
        right_click(view, at);
        let items = menu_items(view);
        key(view, KEY_ESC, 0);
        items
    };
    for kept in ["Desktop", "Documents"] {
        let items = menu_on(&mut view, kept);
        for refused in [Item::Cut, Item::Rename, Item::MoveToTrash] {
            assert!(!items.contains(&refused), "{kept}: {refused:?}");
        }
        assert!(items.contains(&Item::Copy), "{kept}");
    }
    let items = menu_on(&mut view, "Projects");
    assert!(items.contains(&Item::Rename) && items.contains(&Item::MoveToTrash));

    click_row(&mut view, "Documents", 0);
    for (pressed, modifiers) in [
        (KEY_DELETE, 0),
        (KEY_DELETE, SHIFT),
        (KEY_F2, 0),
        (KEY_X, CONTROL),
    ] {
        view.notice = None;
        assert!(view.on_key(pressed, true, modifiers));
        assert!(view.notice.is_some(), "{pressed}: says why");
        assert!(view.rename.is_none(), "{pressed}");
    }
    assert!(
        home.files().join("a.txt").is_file(),
        "Documents and all in it stay"
    );
    assert_eq!(trash::list_trash(&home.0).unwrap_or_default(), []);

    // Dragging a protected home folder onto another folder or sidebar place
    // must also be refused so its sidebar path can never be broken.
    let target = row(&view, "Projects");
    drag(&mut view, "Documents", target);
    assert!(
        home.files().join("a.txt").is_file(),
        "Documents stays in Home after drag onto another folder"
    );
    assert!(!home.0.join("Projects/Documents").exists());
}

#[test]
fn rows_dropped_on_downloads_or_the_desktop_make_it_first() {
    let home = Home::new();
    let mut view = home.view(&["a.txt", "b.txt"]);
    assert!(!home.0.join("Downloads").exists() && !home.0.join("Desktop").exists());
    drag(&mut view, "a.txt", Action::Place(Place::Favorite(3)));
    drag(&mut view, "b.txt", Action::Place(Place::Favorite(1)));
    assert_eq!(view.notice, None);
    assert!(home.0.join("Downloads/a.txt").is_file());
    assert!(home.0.join("Desktop/b.txt").is_file());
}

#[test]
fn nothing_drops_into_itself_or_trashes_what_holds_the_trash() {
    let home = Home::new();
    std::fs::create_dir_all(home.0.join(".local/share")).expect("share");
    let mut view = home.view(&["Inbox/deep/"]);
    std::os::unix::fs::symlink(home.files().join("Inbox/deep"), home.files().join("Link"))
        .expect("symlink");
    view.refresh();
    let names = |view: &FilesView, names: &[&str]| -> Vec<PathBuf> {
        names.iter().map(|name| view.dir.join(name)).collect()
    };
    let (files, trash) = (
        Action::Place(Place::Favorite(2)),
        Action::Place(Place::Trash),
    );
    let link = row(&view, "Link");
    assert_eq!(
        view.drop_target(Some(link), &names(&view, &["Inbox"])),
        None,
        "into itself, linked"
    );
    assert_eq!(
        view.drop_target(Some(files), &names(&view, &["Inbox"])),
        None,
        "already there"
    );

    click(&mut view, Action::Place(Place::Home));
    assert_eq!(
        view.drop_target(Some(files), &names(&view, &["Documents"])),
        None,
        "onto itself"
    );
    assert_eq!(
        view.drop_target(Some(trash), &names(&view, &[".local"])),
        None,
        "holds the Trash"
    );
    assert_eq!(
        view.drop_target(Some(trash), &names(&view, &["Documents"])),
        None,
        "one of the home's own folders stays"
    );
    assert_eq!(
        view.drop_target(Some(trash), &names(&view, &["Documents/Inbox"])),
        Some(Target::Trash)
    );

    click(&mut view, files);
    click_row(&mut view, "Inbox", 0);
    key(&mut view, KEY_ENTER, 0);
    assert_eq!(
        view.drop_target(Some(Action::Crumb(1)), &names(&view, &["deep"])),
        Some(Target::Folder(home.files())),
        "out to a folder holding it"
    );
}

#[test]
fn a_move_that_took_a_numbered_name_comes_back_under_its_own() {
    let home = Home::new();
    let mut view = home.view(&["a.txt", "Inbox/a.txt"]);
    let to = row(&view, "Inbox");
    drag(&mut view, "a.txt", to);
    assert!(home.files().join("Inbox/a 2.txt").is_file());
    key(&mut view, KEY_Z, CONTROL);
    assert_eq!(view.notice, None);
    assert!(home.files().join("a.txt").is_file());
    assert!(!home.files().join("Inbox/a 2.txt").exists());
    assert!(home.files().join("Inbox/a.txt").is_file(), "untouched");
}

#[test]
fn the_trash_shows_hidden_items_and_ties_by_their_names_in_it() {
    let home = Home::new();
    let mut view = home.view(&[".env", "a.txt", "Inbox/a.txt"]);
    for path in [".env", "a.txt", "Inbox/a.txt"] {
        trash::move_to_trash(&home.0, &home.files().join(path)).expect("trashed");
    }
    click(&mut view, Action::Place(Place::Trash));
    assert!(!view.show_hidden);
    assert_eq!(shown(&view), [".env", "a.txt", "a.txt"]);
    let names: Vec<&OsStr> = view
        .shown
        .iter()
        .map(|&index| view.entries[index].name.as_os_str())
        .collect();
    assert_eq!(names, [".env", "a.txt", "a.txt (2)"]);
    assert_eq!(view.empty_state(), None);
}

#[test]
fn undo_tracks_renamed_file_when_restore_picks_a_numbered_name() {
    let home = Home::new();
    let mut view = home.view(&["a.txt", "Inbox/placeholder.txt"]);
    std::fs::write(home.files().join("a.txt"), "original").expect("write");
    // 1. Rename a.txt -> b.txt.
    click_row(&mut view, "a.txt", 0);
    key(&mut view, KEY_F2, 0);
    type_text(&mut view, "b");
    key(&mut view, KEY_ENTER, 0);
    assert!(home.files().join("b.txt").is_file());
    // 2. Move b.txt -> Inbox/b.txt.
    let inbox = row(&view, "Inbox");
    drag(&mut view, "b.txt", inbox);
    assert!(home.files().join("Inbox/b.txt").is_file());
    // 3. Place a different b.txt in the original folder.
    std::fs::write(home.files().join("b.txt"), "replacement").expect("write");
    // 4. First Ctrl+Z brings original back as b 2.txt; second Ctrl+Z renames
    //    b 2.txt -> a.txt while leaving replacement b.txt untouched.
    key(&mut view, KEY_Z, CONTROL);
    assert_eq!(view.notice, None);
    assert_eq!(
        std::fs::read_to_string(home.files().join("b 2.txt")).expect("read"),
        "original"
    );
    key(&mut view, KEY_Z, CONTROL);
    assert_eq!(view.notice, None);
    assert_eq!(
        std::fs::read_to_string(home.files().join("a.txt")).expect("read"),
        "original"
    );
    assert_eq!(
        std::fs::read_to_string(home.files().join("b.txt")).expect("read"),
        "replacement"
    );
    assert!(!home.files().join("b 2.txt").exists());
}

#[test]
fn undo_updates_earlier_identity_when_cross_fs_move_changes_inode() {
    let home = Home::new();
    let mut view = home.view(&["a.txt", "Inbox/placeholder.txt"]);
    std::fs::write(home.files().join("a.txt"), "original").expect("write");
    // 1. Rename a.txt -> b.txt.
    click_row(&mut view, "a.txt", 0);
    key(&mut view, KEY_F2, 0);
    type_text(&mut view, "b");
    key(&mut view, KEY_ENTER, 0);
    // 2. Move b.txt -> Inbox/b.txt.
    let inbox = row(&view, "Inbox");
    drag(&mut view, "b.txt", inbox);
    // Simulate a cross-filesystem copy that changed the file's inode on the way
    // into Inbox (different inode than before_id), then restore via Ctrl+Z.
    let in_inbox = home.files().join("Inbox/b.txt");
    let copy_path = home.files().join("Inbox/b-copy.txt");
    std::fs::copy(&in_inbox, &copy_path).expect("copy");
    std::fs::rename(&copy_path, &in_inbox).expect("replace");
    let new_inbox_id = file_id(&in_inbox);
    if let Some(Undo::Move(moves)) = view.undo.last_mut() {
        moves[0].after_id = new_inbox_id;
    }
    // First Ctrl+Z brings b.txt back with the new inode; earlier Rename entry
    // must be updated to that inode even though the path stayed b.txt.
    key(&mut view, KEY_Z, CONTROL);
    assert_eq!(view.notice, None);
    assert!(home.files().join("b.txt").is_file());
    // Second Ctrl+Z must still undo Rename b.txt -> a.txt cleanly.
    key(&mut view, KEY_Z, CONTROL);
    assert_eq!(view.notice, None);
    assert_eq!(
        std::fs::read_to_string(home.files().join("a.txt")).expect("read"),
        "original"
    );
    assert!(!home.files().join("b.txt").exists());
}

/// At 2x the window is the 1x window in twice the pixels, its list layer
/// too, with its click targets where they were.
#[test]
fn a_2x_window_is_the_1x_window_in_twice_the_pixels() {
    let home = Home::new();
    let made = ["Projects/", "notes.md", "photo.png", "archive.zip"];
    let (width, height) = super::super::WINDOW_SIZE;
    let render = |scale: u32| {
        let mut view = home.view(&made);
        let mut pixmap = Pixmap::new(width * scale, height * scale).expect("pixmap");
        let mut labels = LabelCache::new(TextRenderer::bitmap());
        labels.set_scale(i32::try_from(scale).expect("scale"));
        view.render(&mut pixmap, &mut labels, width, height);
        (pixmap, view.hits)
    };
    let (once, once_hits) = render(1);
    let (twice, twice_hits) = render(2);
    assert_eq!(twice_hits, once_hits);
    draw::assert_2x_shows_1x(&twice, &once);
}

#[test]
fn a_button_acts_on_release_over_it_and_slid_off_is_let_go() {
    let home = Home::new();
    let mut view = home.view(&["a.txt"]);
    let (x, y) = center(&view, Action::ToggleHidden);
    view.on_pointer(PointerEvent::Motion { x, y });
    assert_eq!(view.cursor(), "pointer");
    view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
    assert!(!view.show_hidden, "not on the press");
    let (away, _) = center(&view, row(&view, "a.txt"));
    view.on_pointer(PointerEvent::Motion { x: away, y });
    view.on_pointer(PointerEvent::Release { x: away, y });
    assert!(!view.show_hidden, "slid off, let go");
    click(&mut view, Action::ToggleHidden);
    assert!(view.show_hidden, "let go on it, it acts");

    // Let go when the pointer leaves, by Escape, a right click or the
    // window losing focus, it doesn't act when released on it after all.
    let (x, y) = center(&view, Action::ToggleHidden);
    for cancel in 0..4 {
        view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
        assert!(match cancel {
            0 => view.on_pointer(PointerEvent::Leave),
            1 => view.on_key(KEY_ESC, true, 0),
            2 => view.on_pointer(PointerEvent::Menu { x, y }),
            _ => view.on_focus(false),
        });
        view.on_focus(true);
        view.menu = None;
        view.on_pointer(PointerEvent::Motion { x, y });
        view.on_pointer(PointerEvent::Release { x, y });
        assert!(view.show_hidden, "let go ({cancel}), it doesn't act");
    }

    let (x, y) = center(&view, Action::SearchField);
    view.on_pointer(PointerEvent::Motion { x, y });
    assert_eq!(view.cursor(), "text");
    let (x, y) = center(&view, row(&view, "a.txt"));
    view.on_pointer(PointerEvent::Motion { x, y });
    assert_eq!(view.cursor(), "default");
}

#[test]
fn a_second_press_opens_a_folder_only_close_to_the_first() {
    let home = Home::new();
    let mut view = home.view(&["Inbox/"]);
    let (x, y) = center(&view, row(&view, "Inbox"));
    for at in [x, x + DOUBLE_CLICK_SLOP + 1] {
        view.on_pointer(PointerEvent::Press {
            x: at,
            y,
            modifiers: 0,
        });
        view.on_pointer(PointerEvent::Release { x: at, y });
    }
    assert_eq!(view.dir, home.files(), "too far apart");
    let (x, y) = center(&view, row(&view, "Inbox"));
    for at in [x, x + DOUBLE_CLICK_SLOP] {
        view.on_pointer(PointerEvent::Press {
            x: at,
            y,
            modifiers: 0,
        });
        view.on_pointer(PointerEvent::Release { x: at, y });
    }
    assert_eq!(view.dir, home.files().join("Inbox"));
}

#[test]
fn the_wheel_glides_the_list_to_rest() {
    let home = Home::new();
    let names: Vec<String> = (0..40).map(|index| format!("{index:02}.txt")).collect();
    let made: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut view = home.view(&made);
    assert!(view.on_scroll(0, 200, (0.0, 120.0), true));
    assert!(view.animating(), "it glides");
    assert_eq!(view.scroll.offset(), 0, "from where it was");
    view.scroll.advance(Instant::now() + Duration::from_secs(1));
    assert_eq!(view.scroll.offset(), 120);
    assert!(!view.animating(), "and rests");
    // A touchpad's scroll, already smooth, moves the list at once.
    assert!(view.on_scroll(0, 200, (0.0, 30.0), false));
    assert!(!view.animating());
    assert_eq!(view.scroll.offset(), 150);
    assert!(view.on_scroll(0, 200, (0.0, -10_000.0), true));
    view.scroll.advance(Instant::now() + Duration::from_secs(2));
    assert_eq!(view.scroll.offset(), 0, "no further than the top");
}

#[test]
fn a_menu_fades_in_and_fades_out_where_it_was() {
    let home = Home::new();
    let mut view = home.view(&["a.txt"]);
    let at = center(&view, row(&view, "a.txt"));
    right_click(&mut view, at);
    assert!(view.animating(), "it fades in");
    assert!(
        view.hits
            .iter()
            .any(|(_, hit)| matches!(hit, Action::Menu(_)))
    );
    key(&mut view, KEY_ESC, 0);
    assert!(view.menu.is_none());
    assert!(view.drawn_menu.is_some(), "still fading out");
    assert!(view.animating());
    assert!(
        !view
            .hits
            .iter()
            .any(|(_, hit)| matches!(hit, Action::Menu(_))),
        "a fading menu takes no clicks"
    );
    let (width, height) = super::super::WINDOW_SIZE;
    let mut pixmap = Pixmap::new(width, height).expect("pixmap");
    let mut labels = LabelCache::new(TextRenderer::bitmap());
    view.draw(&mut pixmap, &mut labels, Instant::now() + FAST);
    assert!(view.drawn_menu.is_none(), "then gone");

    // A still picture shows a menu just opened in full.
    right_click(&mut view, at);
    view.finish_animations();
    assert!(!view.animating());
    draw(&mut view);
    assert!(
        view.drawn_menu.is_some() && !view.animating(),
        "drawn at rest"
    );
}

#[test]
fn reduced_motion_settles_files_scroll_and_menu_without_animating() {
    let home = Home::new();
    let names: Vec<String> = (0..40).map(|index| format!("{index:02}.txt")).collect();
    let made: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut view = home.view(&made);
    view.style = ShellStyle::resolve(&Theme::Config(Box::new(hotseat_proto::ThemeConfig {
        reduced_motion: Some(true),
        ..hotseat_proto::ThemeConfig::default()
    })));

    assert!(view.on_scroll(0, 200, (0.0, 120.0), true));
    assert!(!view.animating());
    assert_eq!(view.scroll.offset(), 120);

    let at = center(&view, row(&view, "00.txt"));
    right_click(&mut view, at);
    assert!(!view.animating(), "menu opens without fading");
    assert!(view.drawn_menu.is_some());
    key(&mut view, KEY_ESC, 0);
    assert!(!view.animating(), "menu closes without fading");
    assert!(view.drawn_menu.is_none());
}

#[test]
fn the_cursor_shows_a_drag_and_where_it_would_drop() {
    let home = Home::new();
    let mut view = home.view(&["a.txt", "b.txt", "Inbox/"]);
    let (x, y) = center(&view, row(&view, "a.txt"));
    view.on_pointer(PointerEvent::Motion { x, y });
    view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
    assert_eq!(view.cursor(), "grab", "held, not yet dragged");
    view.on_pointer(PointerEvent::Release { x, y });
    let inbox = row(&view, "Inbox");
    start_drag(&mut view, "a.txt", inbox);
    assert_eq!(view.cursor(), "grabbing", "over a folder it drops into");
    let (x, y) = center(&view, row(&view, "b.txt"));
    view.on_pointer(PointerEvent::Motion { x, y });
    assert_eq!(view.cursor(), "no-drop", "a file takes nothing");
    view.on_pointer(PointerEvent::Release { x, y });
    assert_eq!(view.cursor(), "default");
}

/// The window as drawn now, at 1x.
fn pixels(view: &mut FilesView) -> Vec<u8> {
    let (width, height) = super::super::WINDOW_SIZE;
    let mut pixmap = Pixmap::new(width, height).expect("pixmap");
    let mut labels = LabelCache::new(TextRenderer::bitmap());
    view.render(&mut pixmap, &mut labels, width, height);
    pixmap.take()
}

#[test]
fn a_toolbar_button_shows_its_tooltip_once_the_pointer_rests_on_it() {
    let home = Home::new();
    let mut view = home.view(&["notes.txt"]);
    assert_eq!(view.deadline(), None, "idle: nothing waits");

    let (x, y) = center(&view, Action::NewFolder);
    view.on_pointer(PointerEvent::Motion { x, y });
    let due = view.deadline().expect("it waits");
    let before = pixels(&mut view);
    let early = due
        .checked_sub(Duration::from_millis(1))
        .expect("a moment before");
    assert!(!view.on_deadline(early));
    assert_eq!(view.tooltip.shown(), None, "not before the dwell");
    assert!(view.on_deadline(due), "drawn again");
    assert_eq!(view.tooltip.shown(), Some(Action::NewFolder));
    assert_eq!(view.tooltip_text(Action::NewFolder), Some("New folder"));
    assert_eq!(view.deadline(), None);
    assert_ne!(pixels(&mut view), before, "the tooltip shows");

    // A press puts it away, and resting on still doesn't bring it back.
    view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
    assert_eq!(view.tooltip.shown(), None);
    view.on_pointer(PointerEvent::Release { x, y });
    view.on_pointer(PointerEvent::Motion { x: x + 1, y });
    assert_eq!(view.deadline(), None);

    // Waiting on another button, a key ends the wait, and moving off does.
    let (x, y) = center(&view, Action::ToggleHidden);
    view.on_pointer(PointerEvent::Motion { x, y });
    assert!(view.deadline().is_some());
    view.on_key(KEY_DOWN, true, 0);
    assert_eq!(view.deadline(), None);
    view.on_pointer(PointerEvent::Motion {
        x: x - 200,
        y: y + 200,
    });
    view.on_pointer(PointerEvent::Motion { x, y });
    assert_eq!(
        view.tooltip_text(Action::ToggleHidden),
        Some("Show hidden files")
    );
    assert!(view.deadline().is_some());
    view.on_pointer(PointerEvent::Leave);
    assert_eq!(view.deadline(), None);

    // A key the view leaves to its window, such as Ctrl+V in the search
    // field, still does after putting a tooltip away, which is drawn away.
    click(&mut view, Action::SearchField);
    let (x, y) = center(&view, Action::NewFolder);
    view.on_pointer(PointerEvent::Motion { x, y });
    let due = view.deadline().expect("it waits");
    view.on_deadline(due);
    assert_eq!(view.tooltip.shown(), Some(Action::NewFolder));
    assert!(!view.on_key(KEY_V, true, CONTROL), "left to the window");
    assert_eq!(view.tooltip.shown(), None);
    assert_eq!(view.take_request(), Some(Request::Redraw));
}

/// The path field's text, while it is open.
fn path_field(view: &FilesView) -> Option<&str> {
    view.path.as_ref().map(TextField::text)
}

/// Types `text` into the path field Ctrl+L opens, and presses Enter.
fn go_to(view: &mut FilesView, text: &str) {
    key(view, KEY_L, CONTROL);
    type_text(view, text);
    key(view, KEY_ENTER, 0);
}

#[test]
fn ctrl_l_or_a_click_after_the_breadcrumbs_types_where_to_go() {
    let home = Home::new();
    let mut view = home.view(&["Reports/2026/", "notes.txt"]);
    key(&mut view, KEY_L, CONTROL);
    let field = view.path.as_ref().expect("the path field");
    assert_eq!(field.text(), home.files().to_string_lossy());
    assert_eq!(field.selection(), 0..field.text().len(), "all selected");
    // Typed over it, `~` is the home, and Enter goes there.
    type_text(&mut view, "~/Documents/Reports");
    key(&mut view, KEY_ENTER, 0);
    assert_eq!(view.dir, home.files().join("Reports"));
    assert_eq!(path_field(&view), None, "the breadcrumbs again");

    // What isn't a folder says so, and the field stays to fix it.
    go_to(&mut view, "~/Nowhere");
    assert_eq!(
        view.notice.as_deref(),
        Some("\"~/Nowhere\" isn't a folder.")
    );
    assert_eq!(path_field(&view), Some("~/Nowhere"));
    key(&mut view, KEY_ESC, 0);
    assert_eq!(path_field(&view), None, "Escape gives it up");
    assert_eq!(view.dir, home.files().join("Reports"));
    go_to(&mut view, "../notes.txt");
    assert_eq!(
        view.notice.as_deref(),
        Some("\"../notes.txt\" isn't a folder.")
    );
    key(&mut view, KEY_ESC, 0);
    // Nor does Files go out of the home.
    go_to(&mut view, "/");
    assert_eq!(
        view.notice.as_deref(),
        Some("\"/\" is outside the home folder.")
    );
    key(&mut view, KEY_ESC, 0);
    go_to(&mut view, "~/../..");
    assert_eq!(path_field(&view), Some("~/../.."));
    key(&mut view, KEY_ESC, 0);
    // A relative path goes from the folder shown.
    go_to(&mut view, "./2026");
    assert_eq!(view.dir, home.files().join("Reports/2026"));
    assert_eq!(view.notice, None);
    go_to(&mut view, "~");
    assert_eq!(view.dir, home.0);
    // The folder shown only closes the field, adding no step back.
    let back = view.back.len();
    go_to(&mut view, "~");
    assert_eq!(path_field(&view), None);
    assert_eq!(
        (view.dir.as_path(), view.back.len()),
        (home.0.as_path(), back)
    );

    // The room after the breadcrumbs opens it too; a click elsewhere
    // gives it up.
    click(&mut view, Action::PathBar);
    assert_eq!(path_field(&view), Some(home.0.to_string_lossy().as_ref()));
    click(&mut view, Action::Background);
    assert_eq!(path_field(&view), None);
    assert_eq!(view.dir, home.0);
}

#[test]
fn the_lists_menu_makes_a_text_file_to_name_and_opens_a_terminal_where_it_is() {
    let home = Home::new();
    let (client, asked, desktop) = desktop(&home, &[]);
    let mut view = home.view(&["Reports/"]).with_client(client);
    let background = center(&view, Action::Background);
    right_click(&mut view, background);
    assert_eq!(
        menu_items(&view),
        [
            Item::NewFolder,
            Item::NewTextFile,
            Item::OpenInTerminal,
            Item::ToggleHidden,
            Item::Refresh
        ]
    );
    // A new text file's name is edited at once, "Untitled" selected.
    let line = menu_line(&view, Item::NewTextFile);
    click(&mut view, line);
    assert!(home.files().join("Untitled.txt").is_file());
    let rename = view.rename.as_ref().expect("renaming");
    assert_eq!(
        (rename.field.text(), rename.field.selection()),
        ("Untitled.txt", 0..8)
    );
    key(&mut view, KEY_ESC, 0);
    right_click(&mut view, background);
    let line = menu_line(&view, Item::NewTextFile);
    click(&mut view, line);
    type_text(&mut view, "todo");
    key(&mut view, KEY_ENTER, 0);
    assert!(home.files().join("todo.txt").is_file());
    assert!(home.files().join("Untitled.txt").is_file());
    assert!(!home.files().join("Untitled 2.txt").exists());

    // The list's terminal opens in the folder shown, a folder's in it.
    right_click(&mut view, background);
    let line = menu_line(&view, Item::OpenInTerminal);
    click(&mut view, line);
    assert_eq!(
        asked.try_recv(),
        Ok(ShellRequest::OpenTerminal { path: home.files() })
    );
    let at = center(&view, row(&view, "Reports"));
    right_click(&mut view, at);
    assert_eq!(
        menu_items(&view),
        [
            Item::Open,
            Item::OpenInTerminal,
            Item::Cut,
            Item::Copy,
            Item::CopyPath,
            Item::Rename,
            Item::MoveToTrash,
            Item::AddToSidebar,
            Item::Properties
        ]
    );
    let line = menu_line(&view, Item::OpenInTerminal);
    click(&mut view, line);
    assert_eq!(
        asked.try_recv(),
        Ok(ShellRequest::OpenTerminal {
            path: home.files().join("Reports")
        })
    );
    // A file's menu has none.
    let at = center(&view, row(&view, "todo.txt"));
    right_click(&mut view, at);
    assert!(!menu_items(&view).contains(&Item::OpenInTerminal));
    key(&mut view, KEY_ESC, 0);

    // Nor has a link to a folder, or a folder reached through one: a
    // terminal never opens through a link.
    std::os::unix::fs::symlink(home.files().join("Reports"), home.files().join("Linked"))
        .expect("symlink");
    view.refresh();
    let at = center(&view, row(&view, "Linked"));
    right_click(&mut view, at);
    assert!(menu_items(&view).contains(&Item::Open));
    assert!(!menu_items(&view).contains(&Item::OpenInTerminal));
    key(&mut view, KEY_ESC, 0);
    go_to(&mut view, "Linked");
    assert_eq!(view.dir, home.files().join("Linked"));
    let background = center(&view, Action::Background);
    right_click(&mut view, background);
    assert!(menu_items(&view).contains(&Item::NewFolder));
    assert!(!menu_items(&view).contains(&Item::OpenInTerminal));
    key(&mut view, KEY_ESC, 0);

    drop(view);
    desktop.join().expect("the desktop ran");
}

#[test]
fn properties_show_a_file_and_a_folder_until_escape_enter_close_or_a_click_off_them() {
    use std::os::unix::fs::PermissionsExt;

    let home = Home::new();
    let mut view = home.view(&["Reports/a.txt", "Reports/b.txt", "notes.txt"]);
    let notes = home.files().join("notes.txt");
    std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    click_row(&mut view, "notes.txt", 0);
    key(&mut view, KEY_ENTER, ALT);
    let properties = view.properties.clone().expect("shown");
    let bytes = std::fs::metadata(&notes).expect("there").len();
    assert_eq!(
        (properties.name.as_str(), properties.kind.as_str()),
        ("notes.txt", "TXT document")
    );
    assert_eq!(properties.location, home.files().to_string_lossy());
    assert_eq!(properties.size, size_label(bytes));
    assert_eq!(properties.permissions, "rwxr-xr-x");
    // It takes the keys: nothing beneath moves.
    key(&mut view, KEY_UP, 0);
    assert_eq!(selected(&view), ["notes.txt"]);
    key(&mut view, KEY_ESC, 0);
    assert_eq!(view.properties, None);

    // A folder's says how many items it holds.
    let at = center(&view, row(&view, "Reports"));
    right_click(&mut view, at);
    let line = menu_line(&view, Item::Properties);
    click(&mut view, line);
    let properties = view.properties.clone().expect("shown");
    assert_eq!(
        (properties.kind.as_str(), properties.size.as_str()),
        ("Folder", "2 items")
    );
    key(&mut view, KEY_ENTER, 0);
    assert_eq!(view.properties, None, "Enter dismisses it, opening nothing");
    assert_eq!(view.dir, home.files());

    // Its Close button and a press off it dismiss it; one on it doesn't.
    key(&mut view, KEY_ENTER, ALT);
    click(&mut view, Action::CloseProperties);
    assert_eq!(view.properties, None);
    key(&mut view, KEY_ENTER, ALT);
    let card = view.properties_layout().expect("shown").card;
    let on_card = (card.x() + 12, card.y() + 12);
    view.on_pointer(PointerEvent::Press {
        x: on_card.0,
        y: on_card.1,
        modifiers: 0,
    });
    assert!(view.properties.is_some());
    view.on_pointer(PointerEvent::Press {
        x: 4,
        y: 4,
        modifiers: 0,
    });
    assert_eq!(view.properties, None);
    assert_eq!(selected(&view), ["Reports"], "the press did nothing else");

    // A folder that can't be listed still shows, its size unknown.
    let locked = home.files().join("Locked");
    std::fs::create_dir(&locked).expect("folder");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o300)).expect("chmod");
    view.refresh();
    click_row(&mut view, "Locked", 0);
    key(&mut view, KEY_ENTER, ALT);
    let properties = view.properties.clone();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let properties = properties.expect("shown");
    // Root lists any folder: only another user finds it locked.
    let size = if rustix::process::geteuid().is_root() {
        "0 items"
    } else {
        "\u{2014}"
    };
    assert_eq!(
        (properties.kind.as_str(), properties.size.as_str()),
        ("Folder", size)
    );
    key(&mut view, KEY_ESC, 0);

    // In a folder reached through a link, an item's are read too.
    std::os::unix::fs::symlink(home.files().join("Reports"), home.files().join("Linked"))
        .expect("symlink");
    go_to(&mut view, "Linked");
    click_row(&mut view, "a.txt", 0);
    key(&mut view, KEY_ENTER, ALT);
    let properties = view.properties.clone().expect("shown");
    assert_eq!(
        (properties.name.as_str(), properties.kind.as_str()),
        ("a.txt", "TXT document")
    );
    assert_eq!(
        properties.location,
        home.files().join("Linked").to_string_lossy()
    );
}

#[test]
fn files_dragged_over_the_window_ring_where_they_would_drop_and_drop_there() {
    let home = Home::new();
    std::fs::create_dir_all(home.0.join(".local/share")).expect("share");
    let mut view = home.view(&["Inbox/", "notes.txt"]);
    let inbox = center(&view, row(&view, "Inbox"));
    let notes = center(&view, row(&view, "notes.txt"));
    let dropped = home.0.join("upload.png");
    std::fs::write(&dropped, "png").expect("file");

    // Another app's files are known only once dropped: no pill, and any
    // folder takes them.
    assert!(view.on_drag_motion(inbox.0, inbox.1, &[]));
    draw(&mut view);
    let over = view.dragged().expect("a drag over the window");
    assert_eq!(over.0, inbox);
    assert_eq!(
        view.drop_target(view.hit_at(inbox.0, inbox.1), over.1),
        Some(Target::Folder(home.files().join("Inbox")))
    );
    assert!(!view.on_drag_motion(inbox.0, inbox.1, &[]), "nowhere new");
    assert!(view.on_drag_leave());
    assert!(view.dragged().is_none());

    // Dropped on a file's row, they land in the folder shown.
    assert!(view.on_drop(notes.0, notes.1, vec![dropped.clone()], DropAction::Move));
    assert!(home.files().join("upload.png").is_file());
    assert!(!dropped.exists());
    assert!(view.dragged().is_none());

    // The window's own files, dragged out and back, go nowhere they are,
    // nor into themselves, but onto the Trash.
    let own = vec![home.files().join("Inbox")];
    let (trash, files) = (
        Action::Place(Place::Trash),
        Action::Place(Place::Favorite(2)),
    );
    let inbox = center(&view, row(&view, "Inbox"));
    view.on_drag_motion(inbox.0, inbox.1, &own);
    assert_eq!(view.drop_target(view.hit_at(inbox.0, inbox.1), &own), None);
    let at = center(&view, files);
    assert_eq!(view.drop_target(view.hit_at(at.0, at.1), &own), None);
    let at = center(&view, trash);
    view.on_drag_motion(at.0, at.1, &own);
    assert!(view.on_drop(at.0, at.1, own, DropAction::Move));
    assert!(home.trashed().join("Inbox").is_dir());
}

#[test]
fn files_too_many_to_take_say_so() {
    let home = Home::new();
    let mut view = home.view(&["notes.txt"]);
    assert!(view.on_too_many_files());
    assert_eq!(
        view.notice.as_deref(),
        Some("Couldn't take these files: too many items.")
    );
}

#[test]
fn rows_dragged_out_of_the_window_go_on_as_the_compositor_carries_them() {
    let home = Home::new();
    let mut board = Board::default();
    let mut view = home.view(&["a.txt", "b.txt"]);
    click_row(&mut view, "a.txt", 0);
    click_row(&mut view, "b.txt", SHIFT);
    let over = row(&view, "b.txt");
    let to = start_drag(&mut view, "a.txt", over);
    assert!(
        board.serve(&mut view).is_empty(),
        "inside, it stays the view's"
    );
    assert_eq!(
        view.dragged().map(|(_, paths)| paths.len()),
        Some(2),
        "a pill says 2 items"
    );

    let (width, _) = view.size;
    view.on_pointer(PointerEvent::Motion {
        x: width + 30,
        y: to.1,
    });
    let paths = vec![home.files().join("a.txt"), home.files().join("b.txt")];
    assert_eq!(board.serve(&mut view), [paths]);
    assert!(view.drag.is_none(), "the window's own drag is over");
    view.on_pointer(PointerEvent::Release {
        x: width + 30,
        y: to.1,
    });
    assert!(
        home.files().join("a.txt").is_file(),
        "the view moved nothing"
    );
}

#[test]
fn a_marquee_selects_the_rows_it_crosses_and_ctrl_adds_to_the_selection() {
    let home = Home::new();
    let mut view = home.view(&["a.txt", "b.txt", "c.txt", "d.txt"]);
    let list = view.layout().table.list();
    let below = (list.x() + list.width() / 2, list.bottom() - 8);
    assert_eq!(view.hit_at(below.0, below.1), Some(Action::Background));
    let (_, b) = center(&view, row(&view, "b.txt"));
    let (_, d) = center(&view, row(&view, "d.txt"));

    click_row(&mut view, "a.txt", 0);
    view.on_pointer(PointerEvent::Motion {
        x: below.0,
        y: below.1,
    });
    view.on_pointer(PointerEvent::Press {
        x: below.0,
        y: below.1,
        modifiers: 0,
    });
    assert!(
        view.selected.is_empty(),
        "a press around the rows starts afresh"
    );
    assert!(view.on_pointer(PointerEvent::Motion { x: below.0, y: b }));
    draw(&mut view);
    assert_eq!(selected(&view), ["b.txt", "c.txt", "d.txt"]);
    assert!(view.on_pointer(PointerEvent::Motion { x: below.0, y: d }));
    assert_eq!(selected(&view), ["d.txt"], "it follows the pointer back");
    view.on_pointer(PointerEvent::Motion { x: below.0, y: b });
    assert_eq!(view.anchor.as_deref(), Some(OsStr::new("d.txt")));
    assert_eq!(view.cursor.as_deref(), Some(OsStr::new("b.txt")));
    assert!(view.on_pointer(PointerEvent::Release { x: below.0, y: b }));
    assert!(view.marquee.is_none());
    view.on_pointer(PointerEvent::Motion {
        x: below.0,
        y: below.1,
    });
    assert_eq!(
        selected(&view),
        ["b.txt", "c.txt", "d.txt"],
        "release keeps it"
    );

    // With Ctrl, it adds to what is selected.
    click_row(&mut view, "a.txt", 0);
    view.on_pointer(PointerEvent::Press {
        x: below.0,
        y: below.1,
        modifiers: CONTROL,
    });
    view.on_pointer(PointerEvent::Motion { x: below.0, y: d });
    view.on_pointer(PointerEvent::Release { x: below.0, y: d });
    assert_eq!(selected(&view), ["a.txt", "d.txt"]);

    // F2 renames the one row it selected.
    view.on_pointer(PointerEvent::Press {
        x: below.0,
        y: below.1,
        modifiers: 0,
    });
    view.on_pointer(PointerEvent::Motion { x: below.0, y: d });
    view.on_pointer(PointerEvent::Release { x: below.0, y: d });
    assert_eq!(selected(&view), ["d.txt"]);
    key(&mut view, KEY_F2, 0);
    assert_eq!(
        view.rename.as_ref().map(|rename| rename.name.clone()),
        Some(OsString::from("d.txt"))
    );
}

#[test]
fn space_shows_the_one_item_selected_in_quick_look() {
    let home = Home::new();
    let (client, asked, _desktop) = desktop(&home, &[]);
    let mut view = home
        .view(&["notes.txt", "photo.png", "album/"])
        .with_client(client);
    click_row(&mut view, "notes.txt", 0);
    key(&mut view, KEY_SPACE, 0);
    assert_eq!(
        asked.try_recv(),
        Ok(ShellRequest::Preview {
            path: home.files().join("notes.txt")
        })
    );
    // A folder too, but not two items at once, and not while searching.
    click_row(&mut view, "album", 0);
    key(&mut view, KEY_SPACE, 0);
    assert_eq!(
        asked.try_recv(),
        Ok(ShellRequest::Preview {
            path: home.files().join("album")
        })
    );
    click_row(&mut view, "photo.png", CONTROL);
    click_row(&mut view, "notes.txt", CONTROL);
    key(&mut view, KEY_SPACE, 0);
    click_row(&mut view, "photo.png", 0);
    key(&mut view, KEY_F, CONTROL);
    key(&mut view, KEY_SPACE, 0);
    assert_eq!(view.search.text(), " ", "Space types in the search");
    assert!(asked.try_recv().is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn a_linked_folder_refreshes_when_its_target_changes() {
    let home = Home::new();
    let real = home.0.join("real");
    std::fs::create_dir_all(&real).expect("real");
    let link = home.files().join("linked");
    std::os::unix::fs::symlink(&real, &link).expect("link");
    let mut view = home.view(&[]);
    assert!(view.show(link));

    std::fs::write(real.join("added.txt"), "hi").expect("write");
    assert!(crate::watch::tests::readable(
        &view.watch,
        Duration::from_secs(2)
    ));
    view.on_watch();
    let due = view.deadline().expect("due");
    assert!(view.on_deadline(due));
    assert!(
        view.entries
            .iter()
            .any(|entry| entry.name == OsStr::new("added.txt")),
        "linked folder refreshed"
    );
}

/// The relative names of the rows shown, folders opened in place
/// included.
fn names(view: &FilesView) -> Vec<String> {
    view.shown
        .iter()
        .map(|&index| view.entries[index].name.to_string_lossy().into_owned())
        .collect()
}

/// The items a menu shows but can't be chosen.
fn dimmed(view: &FilesView) -> Vec<Item> {
    view.menu
        .as_ref()
        .expect("a menu is open")
        .lines
        .iter()
        .filter_map(|line| match line {
            Line::Dimmed(item) => Some(*item),
            _ => None,
        })
        .collect()
}

#[test]
fn folders_open_in_place_under_their_chevron_and_with_the_arrow_keys() {
    let home = Home::new();
    let mut view = home.view(&["Reports/q1/a.txt", "Reports/b.txt", "c.txt"]);
    assert_eq!(names(&view), ["Reports", "c.txt"]);
    let reports = view.position(OsStr::new("Reports")).expect("shown");
    click(&mut view, Action::Disclose(reports));
    assert_eq!(view.dir, home.files(), "it opens in place");
    assert_eq!(
        names(&view),
        ["Reports", "Reports/q1", "Reports/b.txt", "c.txt"]
    );

    click_row(&mut view, "Reports/q1", 0);
    key(&mut view, KEY_RIGHT, 0);
    assert_eq!(
        names(&view),
        [
            "Reports",
            "Reports/q1",
            "Reports/q1/a.txt",
            "Reports/b.txt",
            "c.txt"
        ]
    );
    click_row(&mut view, "Reports/q1/a.txt", 0);
    key(&mut view, KEY_LEFT, 0);
    assert_eq!(selected(&view), ["Reports/q1"], "left goes to its folder");
    key(&mut view, KEY_LEFT, 0);
    assert_eq!(
        names(&view),
        ["Reports", "Reports/q1", "Reports/b.txt", "c.txt"]
    );

    // Closing a folder closes those in it, and a selection in it goes to it.
    key(&mut view, KEY_RIGHT, 0);
    view.last_press = None;
    click_row(&mut view, "Reports/q1/a.txt", 0);
    let reports = view.position(OsStr::new("Reports")).expect("shown");
    click(&mut view, Action::Disclose(reports));
    assert_eq!(names(&view), ["Reports", "c.txt"]);
    assert_eq!(selected(&view), ["Reports"]);
    key(&mut view, KEY_RIGHT, 0);
    assert_eq!(
        names(&view),
        ["Reports", "Reports/q1", "Reports/b.txt", "c.txt"],
        "what was open in it stays closed"
    );
    // A right click on its chevron is one on its row.
    view.last_press = None;
    click_row(&mut view, "c.txt", 0);
    let reports = view.position(OsStr::new("Reports")).expect("shown");
    let chevron = center(&view, Action::Disclose(reports));
    right_click(&mut view, chevron);
    assert_eq!(selected(&view), ["Reports"]);
    assert!(menu_items(&view).contains(&Item::Rename));
    key(&mut view, KEY_ESC, 0);

    key(&mut view, KEY_ENTER, 0);
    assert_eq!(view.dir, home.files().join("Reports"), "Enter goes in");
    assert_eq!(names(&view), ["q1", "b.txt"]);
}

#[test]
fn items_in_folders_opened_in_place_rename_move_and_delete_where_they_are() {
    let home = Home::new();
    let mut view = home
        .view(&["Reports/b.txt", "Reports/old.txt", "Inbox/", "c.txt"])
        .expand(Path::new("Reports"));
    draw(&mut view);
    click_row(&mut view, "Reports/b.txt", 0);
    key(&mut view, KEY_F2, 0);
    type_text(&mut view, "brief");
    key(&mut view, KEY_ENTER, 0);
    assert!(home.files().join("Reports/brief.txt").is_file());
    assert_eq!(selected(&view), ["Reports/brief.txt"]);

    view.last_press = None;
    click_row(&mut view, "Reports/old.txt", 0);
    key(&mut view, KEY_DELETE, 0);
    assert!(home.trashed().join("old.txt").is_file());
    assert_eq!(
        names(&view),
        ["Inbox", "Reports", "Reports/brief.txt", "c.txt"]
    );

    let to = row(&view, "Inbox");
    drag(&mut view, "Reports/brief.txt", to);
    assert!(home.files().join("Inbox/brief.txt").is_file());
    assert_eq!(names(&view), ["Inbox", "Reports", "c.txt"]);

    // Changed on disk, it shows where it is.
    std::fs::write(home.files().join("Reports/new.txt"), "new").expect("writes");
    view.on_focus(true);
    assert_eq!(
        names(&view),
        ["Inbox", "Reports", "Reports/new.txt", "c.txt"]
    );

    // Renamed, a folder open in place stays open.
    click_row(&mut view, "Reports", 0);
    key(&mut view, KEY_F2, 0);
    type_text(&mut view, "Old");
    key(&mut view, KEY_ENTER, 0);
    assert_eq!(names(&view), ["Inbox", "Old", "Old/new.txt", "c.txt"]);
}

#[test]
fn a_folder_selected_with_what_is_in_it_takes_it_along_once() {
    let home = Home::new();
    let mut view = home
        .view(&["Reports/q1/a.txt", "Reports/b.txt", "Inbox/", "c.txt"])
        .expand(Path::new("Reports"));
    draw(&mut view);
    click_row(&mut view, "Reports", 0);
    click_row(&mut view, "Reports/q1", CONTROL);
    click_row(&mut view, "Reports/b.txt", CONTROL);
    key(&mut view, KEY_C, CONTROL);
    assert_eq!(
        view.clipboard,
        Clipboard::Own {
            cut: false,
            paths: vec![home.files().join("Reports")]
        }
    );

    // Dropped on a folder's chevron, it goes into that folder.
    let inbox = view.position(OsStr::new("Inbox")).expect("shown");
    drag(&mut view, "Reports", Action::Disclose(inbox));
    assert!(home.files().join("Inbox/Reports/q1/a.txt").is_file());
    assert!(home.files().join("Inbox/Reports/b.txt").is_file());
    assert_eq!(view.notice, None, "nothing failed to move");

    let mut view = home.view(&[]).expand(Path::new("Inbox"));
    draw(&mut view);
    click_row(&mut view, "Inbox", 0);
    click_row(&mut view, "Inbox/Reports", CONTROL);
    key(&mut view, KEY_DELETE, 0);
    assert!(home.trashed().join("Inbox/Reports/b.txt").is_file());
    assert_eq!(view.notice, None, "nothing failed to trash");
    assert_eq!(names(&view), ["c.txt"]);
}

#[test]
fn a_linked_folder_never_opens_in_place() {
    let home = Home::new();
    let mut view = home.view(&["Real/inner.txt"]);
    std::os::unix::fs::symlink(home.files().join("Real"), home.files().join("Link"))
        .expect("links");
    view.on_focus(true);
    draw(&mut view);
    let link = view.position(OsStr::new("Link")).expect("shown");
    assert!(
        !view
            .hits
            .iter()
            .any(|(_, hit)| *hit == Action::Disclose(link)),
        "no chevron"
    );
    click_row(&mut view, "Link", 0);
    key(&mut view, KEY_RIGHT, 0);
    assert_eq!(names(&view), ["Link", "Real"]);
}

#[test]
fn folders_pin_to_the_sidebar_reorder_and_unpin_without_touching_the_folder() {
    let home = Home::new();
    let mut view = home.view(&["Projects/", "Music/", "notes.txt"]);
    let bookmarks = home.0.join(".config/gtk-3.0/bookmarks");
    assert!(!bookmarks.exists(), "the defaults until changed");
    assert_eq!(view.favorites.len(), 4);

    let projects = home.files().join("Projects");
    let at = center(&view, row(&view, "Projects"));
    right_click(&mut view, at);
    let line = menu_line(&view, Item::AddToSidebar);
    click(&mut view, line);
    assert_eq!(
        view.favorites.last(),
        Some(&Favorite::Folder {
            path: projects.clone(),
            label: None
        })
    );
    let at = center(&view, row(&view, "Projects"));
    right_click(&mut view, at);
    assert!(
        !menu_items(&view).contains(&Item::AddToSidebar),
        "pinned once"
    );
    key(&mut view, KEY_ESC, 0);
    let at = center(&view, row(&view, "notes.txt"));
    right_click(&mut view, at);
    assert!(
        !menu_items(&view).contains(&Item::AddToSidebar),
        "a folder only"
    );
    key(&mut view, KEY_ESC, 0);

    // A folder dragged onto the sidebar's gap pins it there.
    let (x, y) = center(&view, row(&view, "Music"));
    view.last_press = None;
    view.on_pointer(PointerEvent::Motion { x, y });
    view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
    view.on_pointer(PointerEvent::Motion { x: x + 40, y });
    draw(&mut view);
    let (to_x, to_y) = center(&view, Action::PinGap(0));
    view.on_pointer(PointerEvent::Motion { x: to_x, y: to_y });
    draw(&mut view);
    view.on_pointer(PointerEvent::Release { x: to_x, y: to_y });
    draw(&mut view);
    assert!(home.files().join("Music").is_dir(), "pinned, never moved");
    assert_eq!(
        view.favorites.first(),
        Some(&Favorite::Folder {
            path: home.files().join("Music"),
            label: None
        })
    );

    // A Favorite dragged onto another lands in the gap nearest: over its
    // upper half, the one above it.
    let (x, y) = center(&view, Action::Place(Place::Favorite(5)));
    view.on_pointer(PointerEvent::Motion { x, y });
    view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
    view.on_pointer(PointerEvent::Motion { x, y: y - 12 });
    draw(&mut view);
    let (to_x, to_y) = center(&view, Action::Place(Place::Favorite(1)));
    let to_y = to_y - NAV_ITEM_HEIGHT / 4;
    view.on_pointer(PointerEvent::Motion { x: to_x, y: to_y });
    draw(&mut view);
    view.on_pointer(PointerEvent::Release { x: to_x, y: to_y });
    draw(&mut view);
    assert_eq!(
        view.favorites.get(1),
        Some(&Favorite::Folder {
            path: projects.clone(),
            label: None
        })
    );
    assert!(
        !view.in_trash() && view.dir == home.files(),
        "a move opens nothing"
    );

    // Unpinned, it leaves the sidebar and the folder stays.
    let at = center(&view, Action::Place(Place::Favorite(1)));
    right_click(&mut view, at);
    assert_eq!(
        menu_items(&view),
        [Item::OpenFavorite, Item::RemoveFromSidebar]
    );
    let line = menu_line(&view, Item::RemoveFromSidebar);
    click(&mut view, line);
    assert!(projects.is_dir());
    assert_eq!(view.favorites.len(), 5);

    // What is saved is what another window opens with.
    let again = home.view(&[]);
    assert_eq!(again.favorites, view.favorites);
    let saved = std::fs::read_to_string(&bookmarks).expect("saved");
    assert!(saved.starts_with("file://"), "{saved}");
    assert!(saved.contains("applications:///"), "{saved}");
}

#[test]
fn the_sidebar_pins_no_more_than_it_holds_and_saves_only_a_change() {
    let home = Home::new();
    let made: Vec<String> = (0..MAX_FAVORITES).map(|n| format!("F{n}/")).collect();
    let made: Vec<&str> = made.iter().map(String::as_str).collect();
    let mut view = home.view(&made);
    let bookmarks = home.0.join(".config/gtk-3.0/bookmarks");
    let files = view.favorites.iter().position(
        |favorite| matches!(favorite, Favorite::Folder { path, .. } if *path == home.files()),
    );
    let files = files.expect("the files folder is a Favorite");
    view.pin(&[home.files(), home.files()], files);
    assert!(
        !bookmarks.exists(),
        "pinned in place, nothing changed or saved"
    );

    let folders: Vec<PathBuf> = (0..MAX_FAVORITES)
        .map(|n| home.files().join(format!("F{n}")))
        .collect();
    let end = view.favorites.len();
    view.pin(&folders, end);
    assert_eq!(view.favorites.len(), MAX_FAVORITES);
    assert!(view.notice.is_some(), "it says the sidebar is full");
    assert!(bookmarks.exists(), "what was pinned is saved");
    assert_eq!(home.view(&[]).favorites, view.favorites);
}

#[test]
fn the_applications_favorite_lists_the_apps_and_opens_them() {
    let home = Home::new();
    let apps = home.0.join("apps");
    std::fs::create_dir_all(&apps).expect("dir");
    let entry = |name: &str, extra: &str| {
        format!(
            "[Desktop Entry]\nType=Application\nName={name}\nExec={}\n{extra}",
            name.to_lowercase()
        )
    };
    std::fs::write(apps.join("notes.desktop"), entry("Notes", "")).expect("writes");
    std::fs::write(
        apps.join("hidden.desktop"),
        entry("Hidden", "NoDisplay=true\n"),
    )
    .expect("writes");
    let (client, asked, _desktop) = desktop(&home, &[]);
    let mut view = home
        .view(&[])
        .with_apps_dirs(vec![apps.clone()])
        .with_client(client);
    let applications = view
        .favorites
        .iter()
        .position(|favorite| *favorite == Favorite::Applications)
        .expect("a default");
    click(&mut view, Action::Place(Place::Favorite(applications)));
    assert_eq!(view.selected_place(), Some(Place::Favorite(applications)));
    assert_eq!(shown(&view), ["Chromium", "Notes"], "as the Start menu");
    for absent in [Action::NewFolder, Action::ToggleHidden] {
        assert!(!view.hits.iter().any(|(_, hit)| *hit == absent));
    }
    key(&mut view, KEY_H, CONTROL);
    assert!(!view.show_hidden, "apps have no hidden files");

    click_row(&mut view, "notes", 0);
    key(&mut view, KEY_ENTER, 0);
    assert_eq!(
        asked.try_recv(),
        Ok(ShellRequest::Launch {
            app_id: "notes".to_owned()
        })
    );
    key(&mut view, KEY_SPACE, 0);
    key(&mut view, KEY_DELETE, 0);
    key(&mut view, KEY_ENTER, ALT);
    assert!(asked.try_recv().is_err(), "an app is only opened");
    assert!(view.properties.is_none(), "an app has no properties");
    let note = home.0.join("note.txt");
    std::fs::write(&note, "note").expect("writes");
    assert!(
        !view.on_paste_files(false, vec![note]),
        "nothing pastes here"
    );
    let mut files = std::fs::read_dir(home.files()).expect("lists");
    assert!(files.next().is_none(), "nor where Files was");

    // Installed while shown, it shows once the watch settles.
    std::fs::write(apps.join("clock.desktop"), entry("Clock", "")).expect("writes");
    view.on_focus(true);
    assert_eq!(shown(&view), ["Chromium", "Clock", "Notes"]);

    // Back and Forward return to the apps as to any folder.
    click(&mut view, Action::Place(Place::Home));
    assert_eq!(view.dir, home.0);
    click(&mut view, Action::Back);
    assert_eq!(
        shown(&view),
        ["Chromium", "Clock", "Notes"],
        "Back returns to the apps"
    );
    click(&mut view, Action::Forward);
    assert!(!view.in_applications() && view.dir == home.0);
    click(&mut view, Action::Back);
    click(&mut view, Action::Back);
    assert!(!view.in_applications() && view.dir == home.files());
    click(&mut view, Action::Forward);
    assert!(view.in_applications(), "Forward returns to them too");
}

#[test]
fn the_sidebars_empty_trash_is_shown_dimmed_while_nothing_is_in_it() {
    let home = Home::new();
    let mut view = home.view(&["a.txt"]);
    let trash = center(&view, Action::Place(Place::Trash));
    right_click(&mut view, trash);
    assert_eq!(dimmed(&view), [Item::EmptyTrash]);
    let menu = view.menu.as_ref().expect("a menu is open");
    let line = menu
        .lines
        .iter()
        .position(|line| *line == Line::Dimmed(Item::EmptyTrash))
        .expect("in the menu");
    assert!(
        !view.hits.iter().any(|(_, hit)| *hit == Action::Menu(line)),
        "it can't be clicked"
    );
}

#[test]
fn quick_look_follows_the_selection_while_it_is_open() {
    let home = Home::new();
    let mut view = home.view(&["a.txt", "b.txt"]);
    let look = preview_app::Listener::bind(&home.0.join(preview_app::SOCKET)).expect("binds");
    click_row(&mut view, "a.txt", 0);
    assert_eq!(
        look.drain(),
        Some((preview_app::Ask::Show, home.files().join("a.txt")))
    );
    key(&mut view, KEY_DOWN, 0);
    assert_eq!(
        look.drain(),
        Some((preview_app::Ask::Show, home.files().join("b.txt")))
    );
    key(&mut view, KEY_SPACE, 0);
    assert_eq!(
        look.drain(),
        Some((preview_app::Ask::Toggle, home.files().join("b.txt"))),
        "Space goes to the one open"
    );
}

#[test]
fn many_favorites_scroll_in_the_sidebar_while_trash_stays_visible() {
    let home = Home::new();
    let mut dirs = Vec::new();
    for i in 0..24 {
        let dir = home.0.join(format!("Fav{i:02}"));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dirs.push(dir);
    }
    let mut view = home.view(&[]);
    view.pin(&dirs, 0);
    draw(&mut view);
    let trash = view
        .hits
        .iter()
        .find(|(_, action)| *action == Action::Place(Place::Trash))
        .expect("Trash stays visible")
        .0;
    assert!(
        trash.bottom() <= view.size.1,
        "Trash inside window: {trash:?}"
    );
    assert!(view.max_sidebar_scroll() > 0);
    assert!(view.on_scroll(20, 40, (0.0, 2000.0), false));
    draw(&mut view);
    assert!(
        view.hits
            .iter()
            .any(|(_, action)| *action == Action::Place(Place::Favorite(23))),
        "scrolled to bottom favorite"
    );
}
