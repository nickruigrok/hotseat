mod grid;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hotseat_proto::{InputEvent, MouseButton, SeatMode, TaskbarPosition, Theme, ThemeConfig};

use super::super::{BAR, ShellAction, WindowManager};
use super::{
    DESKTOP_GAP, DESKTOP_MARGIN, DESKTOP_TILE_HEIGHT, DESKTOP_TILE_WIDTH, DesktopDrop, MenuCommand,
    MenuLine, Submenu,
};
use crate::apps::AppEntry;
use crate::damage::Rect;
use crate::files_app::Properties;
use crate::mime::MimeApps;
use crate::shell::desktop::{DesktopItem, DesktopKind};
use crate::shell::text::TextRenderer;
use crate::ui::draw::{BODY, CAPTION};
use crate::ui::icons::{AppIcon, Glyph};
use crate::ui::motion::FAST;
use crate::ui::open_with::OpenWith;
use crate::ui::widgets::{MENU_MARGIN, MENU_PADDING, MENU_WIDTH, MenuEntry, TOOLTIP_DWELL};

const DIR: &str = "/home/seat/Desktop";

fn app(id: &str, name: &str) -> AppEntry {
    AppEntry {
        id: id.to_owned(),
        name: name.to_owned(),
        comment: None,
        program: id.into(),
        args: Vec::new(),
        is_browser: false,
        icon: None,
        icon_name: None,
        ..AppEntry::default()
    }
}

fn item(name: &str, kind: DesktopKind) -> DesktopItem {
    DesktopItem::new(name, kind)
}

/// A folder, a shortcut and two files, in the grid's order.
fn items() -> Vec<DesktopItem> {
    vec![
        item("Projects", DesktopKind::Folder),
        item(
            "editor.desktop",
            DesktopKind::Shortcut(Box::new(app("editor", "Text Editor"))),
        ),
        item("notes.md", DesktopKind::File(Glyph::Text)),
        item("photo.png", DesktopKind::File(Glyph::Image)),
    ]
}

/// A 1280 by 800 desktop showing `items`, with the time as a clock that
/// moves on with each event.
struct Desk {
    wm: WindowManager,
    now: Instant,
}

impl Desk {
    fn new(theme: Theme, items: Vec<DesktopItem>) -> Self {
        let mut wm = WindowManager::new(1280, 800, theme, SeatMode::Human);
        wm.measure_menus_with(TextRenderer::bitmap());
        wm.set_desktop(PathBuf::from(DIR), items);
        wm.take_damage();
        Self {
            wm,
            now: Instant::now(),
        }
    }

    fn input(&mut self, event: &InputEvent) -> Option<ShellAction> {
        // Far enough apart that two presses are a double click only when
        // a test says so.
        self.now += Duration::from_millis(600);
        self.wm.handle_input(event, self.now)
    }

    fn press(&mut self, (x, y): (i32, i32), button: MouseButton) -> Option<ShellAction> {
        let (x, y) = (u16::try_from(x).expect("x"), u16::try_from(y).expect("y"));
        let pressed = self.input(&InputEvent::PointerDown { x, y, button });
        let released = self.input(&InputEvent::PointerUp { x, y, button });
        pressed.or(released)
    }

    fn click(&mut self, at: (i32, i32)) -> Option<ShellAction> {
        self.press(at, MouseButton::Left)
    }

    fn right_click(&mut self, at: (i32, i32)) -> Option<ShellAction> {
        self.press(at, MouseButton::Right)
    }

    /// Two clicks 100 milliseconds apart; what the second did.
    fn double_click(&mut self, at: (i32, i32)) -> Option<ShellAction> {
        let (x, y) = (
            u16::try_from(at.0).expect("x"),
            u16::try_from(at.1).expect("y"),
        );
        let button = MouseButton::Left;
        let mut action = None;
        for _ in 0..2 {
            self.now += Duration::from_millis(50);
            action = self
                .wm
                .handle_input(&InputEvent::PointerDown { x, y, button }, self.now);
            self.now += Duration::from_millis(50);
            self.wm
                .handle_input(&InputEvent::PointerUp { x, y, button }, self.now);
        }
        action
    }

    fn key(&mut self, code: &str) -> Option<ShellAction> {
        self.key_typing(code, 0)
    }

    /// `code` pressed while `modifiers` are held.
    fn chord(&mut self, modifiers: &[&str], code: &str) -> Option<ShellAction> {
        let event = |code: &str, down: bool| {
            let code = code.to_owned();
            if down {
                InputEvent::KeyDown { keysym: 0, code }
            } else {
                InputEvent::KeyUp { keysym: 0, code }
            }
        };
        for modifier in modifiers {
            self.input(&event(modifier, true));
        }
        let action = self.key(code);
        for modifier in modifiers.iter().rev() {
            self.input(&event(modifier, false));
        }
        action
    }

    /// Opens a window snapped to the right half of the screen, clear of
    /// the icons.
    fn window_on_the_right(&mut self) -> crate::shell::WindowId {
        let window = self.wm.add_window("App");
        let code = |code: &str| code.to_owned();
        self.input(&InputEvent::KeyDown {
            keysym: 0,
            code: code("MetaLeft"),
        });
        self.key("ArrowRight");
        self.input(&InputEvent::KeyUp {
            keysym: 0,
            code: code("MetaLeft"),
        });
        assert_eq!(self.wm.window(window).expect("open").rect().x(), 640);
        window
    }

    fn key_typing(&mut self, code: &str, keysym: u32) -> Option<ShellAction> {
        let code = code.to_owned();
        let action = self.input(&InputEvent::KeyDown {
            keysym,
            code: code.clone(),
        });
        self.input(&InputEvent::KeyUp { keysym, code });
        action
    }

    fn type_text(&mut self, text: &str) {
        for typed in text.chars() {
            assert_eq!(self.key_typing("KeyQ", u32::from(typed)), None);
        }
    }

    /// The middle of the `index`th icon.
    fn icon(&self, index: usize) -> (i32, i32) {
        let tile = self.wm.desktop_tile(index).expect("a tile");
        (tile.x() + tile.width() / 2, tile.y() + 20)
    }

    fn selected(&self) -> Option<&str> {
        let index = self.wm.desktop_selected()?;
        Some(self.wm.desktop_items()[index].name.as_str())
    }

    fn lines(&self) -> Vec<MenuLine> {
        self.wm
            .context_menu()
            .map(|menu| menu.lines.clone())
            .unwrap_or_default()
    }

    /// The context menu's lit line.
    fn lit(&self) -> Option<MenuLine> {
        let menu = self.wm.context_menu()?;
        menu.lines.get(menu.hovered?).cloned()
    }

    /// The row of the context menu's item `command`.
    fn row(&self, command: MenuCommand) -> Rect {
        let menu = self.wm.context_menu().expect("a menu");
        let index = menu
            .lines
            .iter()
            .position(|line| *line == MenuLine::Item(command))
            .expect("listed");
        menu.item(index).expect("a row")
    }

    /// Picks the context menu's item `command`.
    fn pick(&mut self, command: MenuCommand) -> Option<ShellAction> {
        let row = self.row(command);
        self.click((row.x() + 10, row.y() + row.height() / 2))
    }

    /// Moves the pointer to `x`, `y`.
    fn hover(&mut self, (x, y): (i32, i32)) {
        let (x, y) = (u16::try_from(x).expect("x"), u16::try_from(y).expect("y"));
        self.input(&InputEvent::PointerMove { x, y });
    }
}

/// An empty spot on the desktop, right of the icons and left of a window
/// on the right half.
const EMPTY: (i32, i32) = (400, 300);
/// A spot in that window.
const IN_WINDOW: (i32, i32) = (900, 300);

fn path(name: &str) -> PathBuf {
    Path::new(DIR).join(name)
}

fn taskbar(position: TaskbarPosition) -> Theme {
    Theme::Config(Box::new(ThemeConfig {
        taskbar: Some(position),
        ..ThemeConfig::default()
    }))
}

#[test]
fn icons_fill_columns_down_from_the_work_areas_corner_wherever_the_taskbar_is() {
    let many: Vec<DesktopItem> = (0..20)
        .map(|index| {
            item(
                &format!("file {index:02}.txt"),
                DesktopKind::File(Glyph::Text),
            )
        })
        .collect();
    for position in [
        TaskbarPosition::Bottom,
        TaskbarPosition::Top,
        TaskbarPosition::Hidden,
    ] {
        let desk = Desk::new(taskbar(position), many.clone());
        let work = desk.wm.work_area();
        let first = desk.wm.desktop_tile(0).expect("a tile");
        assert_eq!(
            first,
            Rect::new_clamped(
                work.x() + DESKTOP_MARGIN,
                work.y() + DESKTOP_MARGIN,
                DESKTOP_TILE_WIDTH,
                DESKTOP_TILE_HEIGHT
            ),
            "{position:?}"
        );
        let rows = (0..many.len())
            .take_while(|&index| desk.wm.desktop_tile(index).expect("a tile").x() == first.x())
            .count();
        let second_column = desk.wm.desktop_tile(rows).expect("a tile");
        assert_eq!(
            (second_column.x(), second_column.y()),
            (first.right() + DESKTOP_GAP, first.y()),
            "{position:?}"
        );
        // A column fills the work area's height, clear of the taskbar.
        let last = desk.wm.desktop_tile(rows - 1).expect("a tile");
        assert!(
            last.bottom() <= work.bottom() - DESKTOP_MARGIN,
            "{position:?}"
        );
        let below = last.bottom() + DESKTOP_GAP + DESKTOP_TILE_HEIGHT;
        assert!(below > work.bottom() - DESKTOP_MARGIN, "{position:?}");
        assert_eq!(desk.wm.desktop_tile(many.len()), None);
    }
    let top = Desk::new(taskbar(TaskbarPosition::Top), many);
    assert_eq!(
        top.wm.desktop_tile(0).expect("a tile").y(),
        BAR.height + BAR.margin + DESKTOP_MARGIN
    );
}

#[test]
fn a_click_selects_an_icon_and_takes_the_keyboard_from_the_window() {
    let mut desk = Desk::new(Theme::default(), items());
    let window = desk.window_on_the_right();
    assert_eq!(desk.wm.focused(), Some(window));

    assert_eq!(desk.click(desk.icon(2)), None);
    assert_eq!(desk.selected(), Some("notes.md"));
    assert_eq!(desk.wm.focused(), None, "the desktop has the keyboard");
    assert_eq!(desk.key("KeyA"), None, "no key reaches the window");

    desk.click(EMPTY);
    assert_eq!(desk.selected(), None);
    // A click on the window gives it the keyboard back.
    desk.click(IN_WINDOW);
    assert_eq!(desk.wm.focused(), Some(window));
    assert!(matches!(desk.key("KeyA"), Some(ShellAction::Key { .. })));
}

#[test]
fn a_double_click_or_enter_opens_an_icon_as_what_it_is() {
    let mut desk = Desk::new(Theme::default(), items());
    assert_eq!(
        desk.double_click(desk.icon(0)),
        Some(ShellAction::OpenDesktopFolder(path("Projects")))
    );
    assert_eq!(
        desk.double_click(desk.icon(1)),
        Some(ShellAction::LaunchApp(app("editor", "Text Editor")))
    );
    assert_eq!(
        desk.double_click(desk.icon(3)),
        Some(ShellAction::OpenDesktopFile(path("photo.png")))
    );
    // Two clicks far apart in time open nothing.
    assert_eq!(desk.click(desk.icon(2)), None);
    assert_eq!(desk.click(desk.icon(2)), None);

    desk.click(desk.icon(2));
    assert_eq!(
        desk.key("Enter"),
        Some(ShellAction::OpenDesktopFile(path("notes.md")))
    );
}

#[test]
fn arrows_move_the_selection_through_the_grid_and_stop_at_its_edges() {
    let many: Vec<DesktopItem> = (0..12)
        .map(|index| {
            item(
                &format!("file {index:02}.txt"),
                DesktopKind::File(Glyph::Text),
            )
        })
        .collect();
    let mut desk = Desk::new(Theme::default(), many);
    let rows = (0..12)
        .take_while(|&index| desk.wm.desktop_tile(index).expect("a tile").x() == DESKTOP_MARGIN)
        .count();
    assert!(rows < 12, "two columns");
    desk.click(EMPTY);
    desk.key("ArrowDown");
    assert_eq!(desk.wm.desktop_selected(), Some(0), "the first icon first");
    desk.key("ArrowUp");
    assert_eq!(desk.wm.desktop_selected(), Some(0), "stops at the top");
    desk.key("ArrowDown");
    assert_eq!(desk.wm.desktop_selected(), Some(1));
    desk.key("ArrowRight");
    assert_eq!(desk.wm.desktop_selected(), Some(1 + rows));
    desk.key("ArrowRight");
    assert_eq!(
        desk.wm.desktop_selected(),
        Some(1 + rows),
        "no third column"
    );
    desk.key("ArrowLeft");
    desk.key("ArrowLeft");
    assert_eq!(desk.wm.desktop_selected(), Some(1), "stops at the left");
    for _ in 0..rows {
        desk.key("ArrowDown");
    }
    assert_eq!(
        desk.wm.desktop_selected(),
        Some(rows - 1),
        "stops at the bottom"
    );
    desk.key("Escape");
    assert_eq!(desk.wm.desktop_selected(), None);
}

#[test]
fn delete_and_f2_act_on_the_selected_icon_and_a_rename_commits_with_enter() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.click(desk.icon(2));
    assert_eq!(
        desk.key("Delete"),
        Some(ShellAction::DesktopTrash(vec!["notes.md".to_owned()])),
        "Delete moves it to the Trash at once"
    );
    assert!(desk.wm.context_menu().is_none());
    assert_eq!(
        desk.chord(&["ShiftLeft"], "Delete"),
        None,
        "Shift+Delete asks first"
    );
    assert_eq!(
        desk.key("Enter"),
        Some(ShellAction::DesktopDelete(vec!["notes.md".to_owned()]))
    );
    assert!(desk.wm.context_menu().is_none());

    assert_eq!(desk.key("F2"), None);
    let (index, _, field) = desk.wm.desktop_rename().expect("renaming");
    assert_eq!(index, 2);
    assert_eq!(field.selection(), 0..5, "the name before its extension");
    desk.type_text("todo");
    desk.key("End");
    for _ in 0..3 {
        assert_eq!(desk.key("Backspace"), None, "keys edit the name");
    }
    assert_eq!(
        desk.key("Enter"),
        Some(ShellAction::DesktopRename {
            from: "notes.md".to_owned(),
            to: "todo".to_owned(),
        })
    );
    assert!(desk.wm.desktop_rename().is_none());

    // Escape gives up, and an unchanged or blank name renames nothing.
    desk.key("F2");
    desk.type_text("x");
    assert_eq!(desk.key("Escape"), None);
    assert!(desk.wm.desktop_rename().is_none());
    desk.key("F2");
    assert_eq!(desk.key("Enter"), None, "unchanged");
    desk.key("F2");
    desk.key("End");
    for _ in "notes.md".chars() {
        desk.key("Backspace");
    }
    desk.type_text("   ");
    assert_eq!(desk.key("Enter"), None, "blank");

    // A shortcut keeps its name.
    desk.click(desk.icon(1));
    desk.key("F2");
    assert!(desk.wm.desktop_rename().is_none());
}

#[test]
fn a_click_elsewhere_commits_a_rename_and_still_does_what_it_does() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.click(desk.icon(0));
    desk.key("F2");
    let (_, field, _) = desk.wm.desktop_rename().expect("renaming");
    // A click in the box keeps editing, the caret where it landed: after
    // the name.
    desk.click((field.right() - 4, field.y() + 4));
    let (_, _, text) = desk.wm.desktop_rename().expect("still renaming");
    assert_eq!(text.selection(), 8..8);
    desk.type_text(" Work");
    assert_eq!(desk.click(desk.icon(3)), None);
    assert!(desk.wm.desktop_rename().is_none());
    assert_eq!(
        desk.wm.take_deferred_action(),
        Some(ShellAction::DesktopRename {
            from: "Projects".to_owned(),
            to: "Projects Work".to_owned(),
        })
    );
    assert_eq!(desk.selected(), Some("photo.png"));
    assert_eq!(desk.wm.take_deferred_action(), None);
}

#[test]
fn the_desktops_context_menu_makes_folders_opens_files_and_refreshes() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.click(desk.icon(2));
    assert_eq!(desk.right_click(EMPTY), None);
    assert_eq!(desk.selected(), None, "a click on the desktop clears it");
    assert_eq!(
        desk.lines(),
        [
            MenuLine::Item(MenuCommand::NewFolder),
            MenuLine::Item(MenuCommand::NewTextFile),
            MenuLine::Divider,
            MenuLine::Item(MenuCommand::SortBy),
            MenuLine::Item(MenuCommand::CleanUp),
            MenuLine::Divider,
            MenuLine::Item(MenuCommand::OpenInFiles),
            MenuLine::Item(MenuCommand::OpenInTerminal),
            MenuLine::Item(MenuCommand::Refresh),
            MenuLine::Divider,
            MenuLine::Item(MenuCommand::Appearance),
        ]
    );
    let menu = desk.wm.context_menu().expect("open").rect;
    assert_eq!((menu.x(), menu.y()), EMPTY, "at the pointer");
    assert_eq!(
        desk.pick(MenuCommand::Appearance),
        Some(ShellAction::OpenSettings)
    );
    desk.right_click(EMPTY);
    assert_eq!(
        desk.pick(MenuCommand::NewFolder),
        Some(ShellAction::DesktopNewFolder)
    );
    assert!(desk.wm.context_menu().is_none());
    desk.right_click(EMPTY);
    assert_eq!(
        desk.pick(MenuCommand::NewTextFile),
        Some(ShellAction::DesktopNewTextFile)
    );
    desk.right_click(EMPTY);
    assert_eq!(
        desk.pick(MenuCommand::OpenInFiles),
        Some(ShellAction::OpenDesktopFolder(PathBuf::from(DIR)))
    );
    desk.right_click(EMPTY);
    assert_eq!(
        desk.pick(MenuCommand::OpenInTerminal),
        Some(ShellAction::OpenTerminal(PathBuf::from(DIR)))
    );
    desk.right_click(EMPTY);
    assert_eq!(
        desk.pick(MenuCommand::Refresh),
        Some(ShellAction::DesktopRefresh)
    );

    // A click on its padding does nothing; one outside closes it, and
    // Escape does too.
    desk.right_click(EMPTY);
    let menu = desk.wm.context_menu().expect("open").rect;
    assert_eq!(
        desk.click((menu.x() + 10, menu.y() + MENU_PADDING / 2)),
        None
    );
    assert!(desk.wm.context_menu().is_some());
    desk.click((300, 600));
    assert!(desk.wm.context_menu().is_none());
    desk.right_click(EMPTY);
    desk.key("Escape");
    assert!(desk.wm.context_menu().is_none());
    // The keyboard picks an item too, stepping over the divider.
    desk.right_click(EMPTY);
    desk.key("ArrowDown");
    desk.key("ArrowDown");
    desk.key("ArrowDown");
    assert_eq!(desk.lit(), Some(MenuLine::Item(MenuCommand::SortBy)));
    desk.key("ArrowDown");
    desk.key("ArrowDown");
    assert_eq!(desk.lit(), Some(MenuLine::Item(MenuCommand::OpenInFiles)));
    assert_eq!(
        desk.key("Enter"),
        Some(ShellAction::OpenDesktopFolder(PathBuf::from(DIR)))
    );
}

#[test]
fn an_icons_context_menu_opens_renames_and_deletes_it() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.right_click(desk.icon(3));
    assert_eq!(desk.selected(), Some("photo.png"), "and selects it");
    assert_eq!(
        desk.lines(),
        [
            MenuLine::Item(MenuCommand::Open),
            MenuLine::Divider,
            MenuLine::Item(MenuCommand::Cut),
            MenuLine::Item(MenuCommand::Copy),
            MenuLine::Divider,
            MenuLine::Item(MenuCommand::Rename),
            MenuLine::Item(MenuCommand::MoveToTrash),
            MenuLine::Divider,
            MenuLine::Item(MenuCommand::Properties),
        ]
    );
    assert_eq!(
        desk.pick(MenuCommand::Open),
        Some(ShellAction::OpenDesktopFile(path("photo.png")))
    );
    desk.right_click(desk.icon(3));
    assert_eq!(
        desk.pick(MenuCommand::Properties),
        Some(ShellAction::DesktopProperties("photo.png".to_owned()))
    );
    desk.right_click(desk.icon(3));
    assert_eq!(
        desk.pick(MenuCommand::MoveToTrash),
        Some(ShellAction::DesktopTrash(vec!["photo.png".to_owned()])),
        "at once, as it can be restored"
    );
    desk.right_click(desk.icon(3));
    assert_eq!(desk.pick(MenuCommand::Rename), None);
    assert_eq!(desk.wm.desktop_rename().map(|(index, ..)| index), Some(3));
    desk.key("Escape");

    desk.right_click(desk.icon(1));
    assert_eq!(
        desk.lines(),
        [
            MenuLine::Item(MenuCommand::Open),
            MenuLine::Divider,
            MenuLine::Item(MenuCommand::Cut),
            MenuLine::Item(MenuCommand::Copy),
            MenuLine::Divider,
            MenuLine::Item(MenuCommand::MoveToTrash),
            MenuLine::Divider,
            MenuLine::Item(MenuCommand::Properties),
        ]
    );
    assert_eq!(
        desk.pick(MenuCommand::Open),
        Some(ShellAction::LaunchApp(app("editor", "Text Editor")))
    );

    // A folder opens in a terminal too.
    desk.right_click(desk.icon(0));
    assert_eq!(
        desk.lines(),
        [
            MenuLine::Item(MenuCommand::Open),
            MenuLine::Item(MenuCommand::OpenInTerminal),
            MenuLine::Divider,
            MenuLine::Item(MenuCommand::Cut),
            MenuLine::Item(MenuCommand::Copy),
            MenuLine::Divider,
            MenuLine::Item(MenuCommand::Rename),
            MenuLine::Item(MenuCommand::MoveToTrash),
            MenuLine::Divider,
            MenuLine::Item(MenuCommand::Properties),
        ]
    );
    assert_eq!(
        desk.pick(MenuCommand::OpenInTerminal),
        Some(ShellAction::OpenTerminal(path("Projects")))
    );

    // A link to a folder doesn't: a terminal never opens through one.
    let linked = DesktopItem {
        link: true,
        ..item("Linked", DesktopKind::Folder)
    };
    desk.wm.set_desktop(PathBuf::from(DIR), vec![linked]);
    desk.right_click(desk.icon(0));
    assert!(desk.lines().contains(&MenuLine::Item(MenuCommand::Open)));
    assert!(
        !desk
            .lines()
            .contains(&MenuLine::Item(MenuCommand::OpenInTerminal))
    );
}

/// A desktop whose apps open `notes.md`: an editor declaring Markdown, a
/// `NoDisplay` viewer declaring it too, and the browser.
fn handler_desk() -> Desk {
    let mut desk = Desk::new(Theme::default(), items());
    let markdown = vec!["text/markdown".to_owned()];
    let editor = AppEntry {
        mime_types: markdown.clone(),
        ..app("editor", "Text Editor")
    };
    let viewer = AppEntry {
        mime_types: markdown,
        no_display: true,
        ..app("viewer", "Viewer")
    };
    let browser = AppEntry {
        is_browser: true,
        ..app("chromium", "Chromium")
    };
    desk.wm.set_apps(vec![browser, editor, viewer]);
    desk
}

impl Desk {
    /// The open context menu's `Open with` submenu.
    fn open_with(&self) -> &OpenWith {
        let menu = self.wm.context_menu().expect("a menu");
        match menu.submenu.as_ref() {
            Some(Submenu::OpenWith(open_with)) => open_with,
            other => panic!("an Open with submenu, not {other:?}"),
        }
    }

    /// The open submenu's lines as text: each item's label, its mark and
    /// its check, each caption after `#`, and `---` for a divider.
    fn submenu_lines(&self) -> Vec<String> {
        let open_with = self.open_with();
        assert!(open_with.is_open(), "the submenu is open");
        open_with
            .entries(|index| index)
            .iter()
            .map(|entry| match entry {
                MenuEntry::Item(item) => {
                    let mark = item.shortcut.map(|mark| format!(" [{mark}]"));
                    let check = item.checked.map(|checked| format!(" ({checked})"));
                    format!(
                        "{}{}{}",
                        item.label,
                        mark.unwrap_or_default(),
                        check.unwrap_or_default()
                    )
                }
                MenuEntry::Caption(text) => format!("# {text}"),
                MenuEntry::Divider => "---".to_owned(),
            })
            .collect()
    }

    /// The middle of the open submenu's `index`th line.
    fn submenu_item(&self, index: usize) -> (i32, i32) {
        let menu = self.wm.context_menu().expect("a menu");
        let row = menu.submenu_item(index).expect("an item");
        (row.x() + 10, row.y() + row.height() / 2)
    }

    /// The middle of the context menu's item `command`.
    fn middle(&self, command: MenuCommand) -> (i32, i32) {
        let row = self.row(command);
        (row.x() + 10, row.y() + row.height() / 2)
    }
}

/// A file's page shows its default app's icon unless that is the browser,
/// and its menu offers the apps that open it, `NoDisplay` ones too, in
/// an `Open with` submenu, which opens it once with one of them.
#[test]
fn a_files_apps_open_it_from_a_submenu_and_its_page_shows_its_default_app() {
    let mut desk = handler_desk();
    let editor = desk
        .wm
        .apps()
        .iter()
        .find(|app| app.id == "editor")
        .cloned();
    assert!(
        desk.wm.apps().iter().all(|app| app.id != "viewer"),
        "a NoDisplay app stays out of the Start menu"
    );
    assert_eq!(
        desk.wm.desktop_handler_icon(2),
        editor.as_ref().map(AppIcon::for_app).as_ref()
    );
    assert_eq!(
        desk.wm.desktop_handler_icon(3),
        None,
        "only the browser opens it"
    );
    assert_eq!(
        desk.wm.desktop_handler_icon(1),
        None,
        "a shortcut shows none"
    );
    assert_eq!(desk.wm.desktop_handler_icon(0), None, "nor a folder");

    desk.right_click(desk.icon(2));
    assert_eq!(
        desk.lines(),
        [
            MenuLine::Item(MenuCommand::Open),
            MenuLine::Item(MenuCommand::OpenWith),
            MenuLine::Divider,
            MenuLine::Item(MenuCommand::Cut),
            MenuLine::Item(MenuCommand::Copy),
            MenuLine::Divider,
            MenuLine::Item(MenuCommand::Rename),
            MenuLine::Item(MenuCommand::MoveToTrash),
            MenuLine::Divider,
            MenuLine::Item(MenuCommand::Properties),
        ]
    );
    assert!(!desk.open_with().is_open(), "shut until pointed at");
    // Pointing at `Open with` opens its submenu beside the menu, its first
    // app level with the row.
    desk.hover(desk.middle(MenuCommand::OpenWith));
    assert_eq!(desk.lit(), Some(MenuLine::Item(MenuCommand::OpenWith)));
    assert_eq!(
        desk.submenu_lines(),
        [
            "Text Editor [Default]",
            "Viewer",
            "Chromium",
            "---",
            "Change default…"
        ]
    );
    let menu = desk.wm.context_menu().expect("a menu");
    let submenu = menu.submenu().expect("open");
    let trigger = desk.row(MenuCommand::OpenWith);
    assert!(submenu.x() < menu.rect.right() && submenu.right() > menu.rect.right());
    assert_eq!(menu.submenu_item(0).map(Rect::y), Some(trigger.y()));
    assert_eq!(menu.area(), menu.rect.union(submenu));
    // The seam between them and the submenu's own padding keep it open.
    for (x, y) in [
        (menu.rect.right() - 1, trigger.y() + 4),
        (submenu.x() + 2, submenu.y() + 1),
    ] {
        desk.hover((x, y));
        assert!(desk.open_with().is_open(), "{x},{y}");
    }
    desk.hover(desk.submenu_item(1));
    assert_eq!(desk.open_with().hovered(), Some(1));
    assert_eq!(desk.lit(), Some(MenuLine::Item(MenuCommand::OpenWith)));
    // Any other item shuts it.
    desk.hover(desk.middle(MenuCommand::Rename));
    assert!(!desk.open_with().is_open());

    // Clicking an app opens the file once with it, and closes both.
    desk.hover(desk.middle(MenuCommand::OpenWith));
    assert_eq!(
        desk.click(desk.submenu_item(1)),
        Some(ShellAction::OpenDesktopFileWith {
            path: path("notes.md"),
            app_id: "viewer".to_owned(),
        })
    );
    assert_eq!(desk.wm.context_menu(), None);

    // Clicking `Open with` opens it too; one app alone offers no other
    // default.
    desk.right_click(desk.icon(3));
    desk.pick(MenuCommand::OpenWith);
    assert_eq!(desk.submenu_lines(), ["Chromium [Default]"]);
    desk.key("Escape");

    // The browser chosen as its default opens anything: its page shows
    // its kind again.
    desk.wm.set_mime_apps(MimeApps::parse(
        "[Default Applications]\ntext/markdown=chromium.desktop\n",
    ));
    assert_eq!(desk.wm.desktop_handler_icon(2), None);
    assert_eq!(
        desk.double_click(desk.icon(2)),
        Some(ShellAction::OpenDesktopFile(path("notes.md")))
    );
}

/// `Change default…` turns the submenu into a pick of the file's default,
/// the current one checked, in place: an app chosen there becomes it, and
/// clicking elsewhere or `Escape` gives the pick up.
#[test]
fn change_default_picks_a_files_default_app_in_place() {
    let mut desk = handler_desk();
    desk.right_click(desk.icon(2));
    desk.hover(desk.middle(MenuCommand::OpenWith));
    assert_eq!(desk.click(desk.submenu_item(4)), None);
    assert!(desk.open_with().is_picking());
    assert_eq!(
        desk.submenu_lines(),
        [
            "# Default for .md",
            "Text Editor (true)",
            "Viewer (false)",
            "Chromium (false)"
        ]
    );
    assert_eq!(
        desk.click(desk.submenu_item(2)),
        Some(ShellAction::SetDesktopFileDefault {
            path: path("notes.md"),
            app_id: "viewer".to_owned(),
        })
    );
    assert_eq!(desk.wm.context_menu(), None);

    // A click elsewhere gives it up.
    desk.right_click(desk.icon(2));
    desk.hover(desk.middle(MenuCommand::OpenWith));
    desk.click(desk.submenu_item(4));
    let area = desk.wm.context_menu().expect("open").area();
    let elsewhere = (area.right() + 40, area.bottom() + 40);
    assert_eq!(desk.click(elsewhere), None);
    assert_eq!(desk.wm.context_menu(), None);
    // As does `Escape`.
    desk.right_click(desk.icon(2));
    desk.hover(desk.middle(MenuCommand::OpenWith));
    desk.click(desk.submenu_item(4));
    assert_eq!(desk.key("Escape"), None);
    assert_eq!(desk.wm.context_menu(), None);
}

/// The keys reach the submenu: the right arrow or `Enter` on `Open with`
/// opens it, the arrows move through it and the left arrow shuts it.
#[test]
fn the_keys_open_and_walk_the_open_with_submenu() {
    let mut desk = handler_desk();
    desk.right_click(desk.icon(2));
    desk.key("ArrowDown");
    desk.key("ArrowDown");
    assert_eq!(desk.lit(), Some(MenuLine::Item(MenuCommand::OpenWith)));
    assert!(!desk.open_with().is_open(), "lighting it doesn't open it");
    desk.key("ArrowRight");
    assert_eq!(desk.open_with().hovered(), Some(0), "the keys are in it");
    desk.key("ArrowDown");
    assert_eq!(desk.open_with().hovered(), Some(1));
    desk.key("ArrowLeft");
    assert!(!desk.open_with().is_open());
    assert_eq!(desk.lit(), Some(MenuLine::Item(MenuCommand::OpenWith)));
    desk.key("Enter");
    assert_eq!(desk.open_with().hovered(), Some(0));
    for _ in 0..4 {
        desk.key("ArrowDown");
    }
    assert_eq!(desk.open_with().hovered(), Some(4), "past the divider");
    assert_eq!(desk.key("Enter"), None, "Change default…");
    assert!(desk.open_with().is_picking());
    assert_eq!(desk.open_with().hovered(), Some(1), "the current default");
    desk.key("ArrowDown");
    assert_eq!(
        desk.key("Enter"),
        Some(ShellAction::SetDesktopFileDefault {
            path: path("notes.md"),
            app_id: "viewer".to_owned(),
        })
    );

    // The left arrow gives a pick up; the menu's keys come back.
    desk.right_click(desk.icon(2));
    desk.key("ArrowDown");
    desk.key("ArrowDown");
    desk.key("Enter");
    desk.key("ArrowUp");
    assert_eq!(
        desk.key("Enter"),
        Some(ShellAction::OpenDesktopFileWith {
            path: path("notes.md"),
            app_id: "editor".to_owned(),
        }),
        "Enter opens with the lit app"
    );
    desk.right_click(desk.icon(2));
    desk.key("ArrowDown");
    desk.key("ArrowDown");
    desk.key("ArrowRight");
    desk.key("ArrowUp");
    desk.key("ArrowLeft");
    desk.key("ArrowDown");
    assert_eq!(desk.lit(), Some(MenuLine::Item(MenuCommand::Cut)));
    desk.key("Escape");
    assert_eq!(desk.wm.context_menu(), None);
}

#[test]
fn a_context_menu_flips_to_end_at_the_pointer_near_the_work_areas_edges() {
    let mut desk = Desk::new(Theme::default(), items());
    let work = desk.wm.work_area();
    // Near the bottom-right corner it opens up and left of the pointer.
    let at = (work.right() - 40, work.bottom() - 40);
    desk.right_click(at);
    let menu = desk.wm.context_menu().expect("open").rect;
    assert_eq!((menu.right(), menu.bottom()), at);
    // Right at the corner it keeps a margin from both edges.
    desk.right_click((work.right() - 2, work.bottom() - 2));
    let menu = desk.wm.context_menu().expect("open").rect;
    assert_eq!(menu.right(), work.right() - MENU_MARGIN);
    assert_eq!(menu.bottom(), work.bottom() - MENU_MARGIN);
    // Near the bottom-left, above the taskbar, it rises above the pointer
    // rather than sliding onto the bar.
    let at = (work.x() + 40, work.bottom() - 20);
    desk.right_click(at);
    let menu = desk.wm.context_menu().expect("open").rect;
    assert_eq!((menu.x(), menu.bottom()), at);
    assert!(menu.y() >= work.y() + MENU_MARGIN);
}

#[test]
fn menus_are_as_wide_as_their_text_within_the_menus_widths() {
    let mut desk = Desk::new(Theme::default(), items());
    let width = |desk: &Desk| desk.wm.context_menu().expect("open").rect.width();
    let mut text = TextRenderer::bitmap();
    let mut set = |label: &str, style| text.label_width(label, style);
    desk.right_click(desk.icon(3));
    let icon = width(&desk);
    let widest = set("Move to Trash", BODY) + set("Del", CAPTION);
    assert!(
        icon > widest && icon < MENU_WIDTH.1,
        "Open, Rename and Move to Trash, in the font measured: {icon}"
    );
    desk.right_click(EMPTY);
    let desktop = width(&desk);
    let widest = set("New folder", BODY) + set("Ctrl+Shift+N", CAPTION);
    assert!(
        desktop > widest && desktop > icon,
        "New folder and its shortcut: {desktop}"
    );
    desk.key("Escape");
    // A confirmation is as wide as its question, up to the widest.
    let named = |name: &str| vec![item(name, DesktopKind::File(Glyph::Text))];
    let mut short = Desk::new(Theme::default(), named("a.md"));
    short.click(short.icon(0));
    short.chord(&["ShiftLeft"], "Delete");
    assert!(width(&short) > icon, "as wide as its question");
    let mut huge = Desk::new(Theme::default(), named(&"x".repeat(120)));
    huge.click(huge.icon(0));
    huge.chord(&["ShiftLeft"], "Delete");
    assert_eq!(width(&huge), MENU_WIDTH.1);
}

#[test]
fn shift_delete_asks_first_with_delete_lit_and_cancel_or_escape_keep_the_icon() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.click(desk.icon(3));
    assert_eq!(desk.chord(&["ShiftLeft"], "Delete"), None);
    assert_eq!(
        desk.lines(),
        [
            MenuLine::Caption("Permanently delete \"photo.png\"?".to_owned()),
            MenuLine::Divider,
            MenuLine::Item(MenuCommand::ConfirmDelete),
            MenuLine::Item(MenuCommand::Cancel),
        ]
    );
    assert_eq!(desk.lit(), Some(MenuLine::Item(MenuCommand::ConfirmDelete)));
    assert!(MenuCommand::ConfirmDelete.danger() && !MenuCommand::MoveToTrash.danger());
    assert!(!MenuCommand::Cancel.danger());
    assert_eq!(MenuCommand::ConfirmDelete.shortcut(), Some("Enter"));
    assert_eq!(MenuCommand::Cancel.shortcut(), Some("Esc"));
    // A click on the question does nothing; Cancel keeps the icon.
    let caption = desk
        .wm
        .context_menu()
        .and_then(|menu| menu.row(0))
        .expect("a caption");
    assert_eq!(desk.click((caption.x() + 10, caption.y() + 10)), None);
    assert!(desk.wm.context_menu().is_some());
    assert_eq!(desk.pick(MenuCommand::Cancel), None);
    assert!(desk.wm.context_menu().is_none());

    // The arrows stay on the question's items.
    desk.click(desk.icon(2));
    assert_eq!(desk.chord(&["ShiftLeft"], "Delete"), None);
    let tile = desk.wm.desktop_tile(2).expect("a tile");
    let question = desk.wm.context_menu().expect("asks").rect;
    assert!(question.x() >= tile.right(), "beside the tile");
    desk.key("ArrowUp");
    assert_eq!(desk.lit(), Some(MenuLine::Item(MenuCommand::ConfirmDelete)));
    desk.key("ArrowDown");
    desk.key("ArrowDown");
    assert_eq!(desk.lit(), Some(MenuLine::Item(MenuCommand::Cancel)));
    assert_eq!(desk.key("Enter"), None, "Cancel");
    assert!(desk.wm.context_menu().is_none());
    desk.chord(&["ShiftLeft"], "Delete");
    assert_eq!(desk.key("Escape"), None);
    assert!(desk.wm.context_menu().is_none());
    assert_eq!(desk.selected(), Some("notes.md"), "still there");
    // A click outside closes it too.
    desk.chord(&["ShiftLeft"], "Delete");
    assert_eq!(desk.click(EMPTY), None);
    assert!(desk.wm.context_menu().is_none());
}

#[test]
fn the_pointer_lights_items_but_not_captions_or_dividers() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.right_click(desk.icon(3));
    assert_eq!(desk.lit(), None, "nothing lit under the pointer yet");
    let rename = desk.row(MenuCommand::Rename);
    desk.hover((rename.x() + 10, rename.y() + 4));
    assert_eq!(desk.lit(), Some(MenuLine::Item(MenuCommand::Rename)));
    let divider = desk
        .wm
        .context_menu()
        .and_then(|menu| menu.row(1))
        .expect("a divider");
    assert_eq!(desk.wm.context_menu().and_then(|menu| menu.item(1)), None);
    desk.hover((divider.x() + 10, divider.y() + 4));
    assert_eq!(
        desk.lit(),
        Some(MenuLine::Item(MenuCommand::Rename)),
        "the lit item stays"
    );
}

#[test]
fn the_desktops_keys_make_folders_and_refresh_as_its_menu_shows() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.click(EMPTY);
    assert_eq!(
        desk.chord(&["ControlLeft", "ShiftLeft"], "KeyN"),
        Some(ShellAction::DesktopNewFolder)
    );
    assert_eq!(desk.key("F5"), Some(ShellAction::DesktopRefresh));
    assert_eq!(
        desk.chord(&["ControlLeft"], "KeyR"),
        Some(ShellAction::DesktopRefresh)
    );
    assert_eq!(MenuCommand::NewFolder.shortcut(), Some("Ctrl+Shift+N"));
    assert_eq!(MenuCommand::Refresh.shortcut(), Some("F5"));
    assert_eq!(desk.chord(&["ControlLeft"], "KeyN"), None);
    // While a window has the keyboard, the keys are the window's.
    desk.window_on_the_right();
    assert!(matches!(desk.key("F5"), Some(ShellAction::Key { .. })));
}

#[test]
fn a_start_menu_apps_context_menu_adds_it_to_the_desktop() {
    let mut desk = Desk::new(Theme::default(), items());
    let calculator = app("calc", "Calculator");
    desk.wm
        .set_apps(vec![calculator.clone(), app("files", "Files")]);
    let launcher = desk.wm.taskbar_layout().expect("taskbar").launcher;
    desk.click((launcher.x() + 4, launcher.y() + 4));
    let tile = desk
        .wm
        .launcher_menu_layout()
        .expect("open")
        .item(0)
        .expect("a tile");
    let at = (tile.x() + 10, tile.y() + 10);
    assert_eq!(desk.right_click(at), None, "nothing starts");
    assert_eq!(desk.lines(), [MenuLine::Item(MenuCommand::AddToDesktop)]);
    let label = MenuCommand::AddToDesktop.label();
    let set = TextRenderer::bitmap().label_width(label, BODY);
    let width = desk.wm.context_menu().expect("open").rect.width();
    assert!(width > set && width < MENU_WIDTH.1, "{width}");
    assert!(desk.wm.launcher_menu().is_some(), "over the Start menu");
    assert_eq!(
        desk.pick(MenuCommand::AddToDesktop),
        Some(ShellAction::AddToDesktop {
            app: calculator,
            at: None
        })
    );
    assert!(desk.wm.context_menu().is_none());
    assert!(desk.wm.launcher_menu().is_some());
}

#[test]
fn drops_land_on_the_desktop_or_in_a_folder_but_not_on_windows_or_the_taskbar() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.window_on_the_right();
    let at = |desk: &Desk, (x, y): (i32, i32)| desk.wm.desktop_drop_target(x, y);
    assert_eq!(at(&desk, EMPTY), Some(DesktopDrop::Desktop));
    assert_eq!(
        at(&desk, desk.icon(0)),
        Some(DesktopDrop::Folder("Projects".to_owned()))
    );
    assert_eq!(
        at(&desk, desk.icon(2)),
        Some(DesktopDrop::Desktop),
        "a file's icon"
    );
    assert_eq!(at(&desk, IN_WINDOW), None, "a window");
    let bar = desk.wm.taskbar_layout().expect("taskbar").bar;
    assert_eq!(at(&desk, (bar.x() + bar.width() / 2, bar.y() + 4)), None);
    // A desktop with no folder takes nothing.
    let bare = WindowManager::new(1280, 800, Theme::default(), SeatMode::Human);
    assert_eq!(bare.desktop_drop_target(10, 10), None);
}

#[test]
fn listing_again_keeps_the_selection_while_its_icon_is_there() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.click(desk.icon(3));
    let mut changed = items();
    changed.insert(0, item("Archive", DesktopKind::Folder));
    desk.wm.set_desktop(PathBuf::from(DIR), changed.clone());
    assert_eq!(desk.selected(), Some("photo.png"));
    changed.retain(|item| item.name != "photo.png");
    desk.wm.set_desktop(PathBuf::from(DIR), changed.clone());
    assert_eq!(desk.selected(), None);
    // The same icons again redraw nothing.
    desk.wm.take_damage();
    desk.wm.set_desktop(PathBuf::from(DIR), changed);
    assert_eq!(desk.wm.take_damage(), []);
}

#[test]
fn selecting_redraws_only_the_two_icons() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.click(desk.icon(0));
    desk.wm.take_damage();
    desk.key("ArrowDown");
    let tiles = desk
        .wm
        .desktop_tile(0)
        .expect("a tile")
        .union(desk.wm.desktop_tile(1).expect("a tile"));
    let damage = desk.wm.take_damage();
    assert_ne!(damage, [], "the selection moved");
    assert!(
        damage
            .iter()
            .all(|rect| rect.intersect(tiles) == Some(*rect)),
        "{damage:?}"
    );
}

#[test]
fn arrow_keys_and_wheel_scroll_offscreen_desktop_columns_into_view() {
    let many: Vec<DesktopItem> = (0..60)
        .map(|i| item(&format!("file-{i:02}.txt"), DesktopKind::File(Glyph::Text)))
        .collect();
    let mut wm = WindowManager::new(800, 600, Theme::default(), SeatMode::Human);
    wm.set_desktop(PathBuf::from(DIR), many);
    let work = wm.work_area();

    // Every visible tile stays inside the work area; item 55 starts off-screen.
    assert!(wm.desktop_tile(0).is_some());
    assert!(wm.desktop_tile(55).is_none());
    for index in 0..60 {
        if let Some(tile) = wm.desktop_tile(index) {
            assert!(tile.right() <= work.right(), "tile {index} stays on screen");
        }
    }

    // Selecting item 0 and stepping right reveals item 55 within work_area.
    let mut now = Instant::now();
    let mut step = || {
        now += Duration::from_millis(50);
        now
    };
    let wheel = |wm: &mut WindowManager, dy, at| {
        wm.handle_input(
            &InputEvent::Wheel {
                x: 400,
                y: 300,
                dx: 0,
                dy,
                continuous: false,
            },
            at,
        );
    };
    let first = wm.desktop_tile(0).expect("first");
    let (fx, fy) = (
        u16::try_from(first.x() + 10).expect("x"),
        u16::try_from(first.y() + 10).expect("y"),
    );
    wm.handle_input(
        &InputEvent::PointerDown {
            x: fx,
            y: fy,
            button: MouseButton::Left,
        },
        step(),
    );
    wm.handle_input(
        &InputEvent::PointerUp {
            x: fx,
            y: fy,
            button: MouseButton::Left,
        },
        step(),
    );
    for _ in 0..15 {
        wm.handle_input(
            &InputEvent::KeyDown {
                keysym: 0,
                code: "ArrowRight".to_owned(),
            },
            step(),
        );
    }
    let revealed = wm.desktop_tile(55).expect("item 55 scrolled into view");
    assert!(revealed.x() >= work.x() && revealed.right() <= work.right());
    assert!(wm.desktop_tile(0).is_none(), "earlier column scrolled off");

    // Scrolling back with the wheel brings column 0 back into view and emits
    // damage covering the visible grid (never empty).
    wm.take_damage();
    wheel(&mut wm, -1, step());
    assert!(
        !wm.take_damage().is_empty(),
        "scrolling emits desktop damage"
    );
    for _ in 0..14 {
        wheel(&mut wm, -1, step());
    }
    assert!(wm.desktop_tile(0).is_some());
    assert!(wm.desktop_tile(55).is_none());

    // Starting an inline rename on icon 0 and scrolling with the wheel commits
    // the rename instead of leaving a hidden rename active.
    wm.begin_desktop_rename("file-00.txt");
    wm.handle_input(
        &InputEvent::KeyDown {
            keysym: u32::from('X'),
            code: "KeyX".to_owned(),
        },
        step(),
    );
    wheel(&mut wm, 1, step());
    assert!(wm.desktop_rename().is_none());
    assert_eq!(
        wm.take_deferred_action(),
        Some(ShellAction::DesktopRename {
            from: "file-00.txt".to_owned(),
            to: "X.txt".to_owned(),
        })
    );
}

#[test]
fn desktop_focus_tracks_window_lifecycle_and_damages_selected_tile() {
    let mut desk = Desk::new(Theme::default(), items());
    // With no windows open, the desktop already holds keyboard focus.
    assert!(desk.wm.desktop_focused());
    desk.key("ArrowDown");
    assert_eq!(desk.selected(), Some("Projects"));
    assert!(desk.wm.desktop_focused());
    let tile = desk.wm.desktop_tile(0).expect("Projects tile");

    // Opening a window takes focus away and damages the selected tile so
    // its pill repaints from accent to neutral.
    desk.wm.take_damage();
    let window = desk.wm.add_window("App");
    assert!(!desk.wm.desktop_focused());
    let damage = desk.wm.take_damage();
    assert!(
        damage.iter().any(|rect| rect.intersect(tile) == Some(tile)),
        "adding a window damages the selected tile: {damage:?}"
    );

    // Minimizing the only window returns keyboard focus to the desktop and
    // damages the selected tile so its pill repaints back to accent.
    desk.wm.minimize_window(window);
    assert!(desk.wm.desktop_focused());
    let damage = desk.wm.take_damage();
    assert!(
        damage.iter().any(|rect| rect.intersect(tile) == Some(tile)),
        "minimizing the last window damages the selected tile: {damage:?}"
    );

    // Closing a newly focused window also returns focus and repaints the tile.
    let window2 = desk.wm.add_window("App 2");
    assert!(!desk.wm.desktop_focused());
    desk.wm.take_damage();
    assert!(desk.wm.remove_window(window2));
    assert!(desk.wm.desktop_focused());
    let damage = desk.wm.take_damage();
    assert!(
        damage.iter().any(|rect| rect.intersect(tile) == Some(tile)),
        "closing the last window damages the selected tile: {damage:?}"
    );
}

/// What the Properties card shows of `notes.md`.
fn notes_properties() -> Properties {
    Properties {
        name: "notes.md".to_owned(),
        kind: "MD document".to_owned(),
        location: DIR.to_owned(),
        size: "5 bytes".to_owned(),
        modified: "12 Mar 2026, 07:20".to_owned(),
        permissions: "rw-r--r--".to_owned(),
    }
}

#[test]
fn alt_enter_asks_for_the_selected_icons_properties_but_not_the_trashs() {
    let mut desk = Desk::new(Theme::default(), trash_items(true));
    desk.click(desk.icon(1));
    assert_eq!(
        desk.chord(&["AltLeft"], "Enter"),
        Some(ShellAction::DesktopProperties("notes.md".to_owned()))
    );
    desk.click(desk.icon(0));
    assert_eq!(desk.chord(&["AltLeft"], "Enter"), None);
    desk.click(EMPTY);
    assert_eq!(desk.chord(&["AltLeft"], "Enter"), None, "nothing selected");
}

#[test]
fn the_properties_card_sits_mid_screen_and_takes_every_key_and_press_until_dismissed() {
    let mut desk = Desk::new(Theme::default(), trash_items(false));
    let show = |desk: &mut Desk| {
        desk.wm.show_desktop_properties(notes_properties());
        desk.wm.desktop_properties().map(|(_, layout)| layout)
    };
    let layout = show(&mut desk).expect("shown");
    let (width, height) = desk.wm.size();
    let card = layout.card;
    assert_eq!(
        (card.x() + card.width() / 2, card.y() + card.height() / 2),
        (width / 2, height / 2),
        "centered on the screen"
    );
    assert!(card.contains(layout.close.x(), layout.close.y()));
    assert!(
        desk.wm
            .take_damage()
            .iter()
            .any(|rect| rect.intersect(card) == Some(card)),
        "drawn"
    );
    let shown = |desk: &Desk| {
        desk.wm
            .desktop_properties()
            .map(|(properties, _)| properties.clone())
    };
    assert_eq!(shown(&desk), Some(notes_properties()));

    // Other keys and presses on the card reach nothing beneath.
    assert_eq!(desk.key("Delete"), None);
    assert_eq!(desk.click((card.x() + 20, card.y() + 20)), None);
    assert_eq!(shown(&desk), Some(notes_properties()));
    // Escape, Enter, Close and a press off it each dismiss it, the last
    // selecting nothing beneath.
    desk.key("Escape");
    assert_eq!(shown(&desk), None);
    show(&mut desk);
    desk.key("Enter");
    assert_eq!(shown(&desk), None);
    show(&mut desk);
    desk.click((layout.close.x() + 5, layout.close.y() + 5));
    assert_eq!(shown(&desk), None);
    show(&mut desk);
    assert_eq!(desk.click(desk.icon(1)), None);
    assert_eq!(shown(&desk), None);
    assert_eq!(desk.selected(), None);
    // Taken over, it closes.
    show(&mut desk);
    desk.wm.reset_input();
    assert_eq!(shown(&desk), None);
}

#[test]
fn nothing_beneath_the_properties_card_lights_up_or_shows_a_tooltip() {
    let mut desk = Desk::new(Theme::default(), trash_items(false));
    let clock = desk
        .wm
        .taskbar_layout()
        .and_then(|layout| layout.clock)
        .expect("a clock");
    let (x, y) = (
        u16::try_from(clock.x() + 4).expect("x"),
        u16::try_from(clock.y() + 4).expect("y"),
    );
    desk.input(&InputEvent::PointerMove { x, y });
    assert!(desk.wm.hover().is_some(), "lit before the card shows");
    desk.wm.show_desktop_properties(notes_properties());
    assert_eq!(desk.wm.hover(), None, "put out by the card");
    desk.input(&InputEvent::PointerMove { x: x + 1, y });
    assert_eq!(desk.wm.hover(), None);
    assert_eq!(desk.wm.cursor(), "default");
    desk.wm.tick(desk.now + TOOLTIP_DWELL);
    assert_eq!(desk.wm.tooltip(), None, "no tooltip over the card");
    desk.key("Escape");
    desk.input(&InputEvent::PointerMove { x, y });
    assert!(desk.wm.hover().is_some(), "lit again once it goes");
}

/// The Trash, `full` or not, first, then a file.
fn trash_items(full: bool) -> Vec<DesktopItem> {
    vec![
        DesktopItem::trash(full),
        item("notes.md", DesktopKind::File(Glyph::Text)),
    ]
}

#[test]
fn the_trash_sits_top_left_opens_in_files_and_keeps_its_name() {
    let mut desk = Desk::new(Theme::default(), trash_items(false));
    let tile = desk.wm.desktop_tile(0).expect("a tile");
    let work = desk.wm.work_area();
    assert_eq!(
        (tile.x(), tile.y()),
        (work.x() + DESKTOP_MARGIN, work.y() + DESKTOP_MARGIN)
    );
    assert_eq!(desk.wm.desktop_items()[0].label(), "Trash");
    assert_eq!(
        desk.double_click(desk.icon(0)),
        Some(ShellAction::OpenTrash)
    );
    desk.click(desk.icon(0));
    assert_eq!(desk.key("Enter"), Some(ShellAction::OpenTrash));
    assert_eq!(desk.key("F2"), None);
    assert!(desk.wm.desktop_rename().is_none(), "it keeps its name");
    let (x, y) = desk.icon(0);
    assert_eq!(
        desk.wm.desktop_drop_target(x, y),
        Some(DesktopDrop::Trash),
        "files dropped on it go to the Trash"
    );
    assert_eq!(desk.key("Delete"), None);
    assert_eq!(desk.chord(&["ShiftLeft"], "Delete"), None);
    assert!(desk.wm.context_menu().is_none(), "and is never deleted");
    // An empty Trash's menu only opens it.
    desk.right_click(desk.icon(0));
    assert_eq!(desk.lines(), [MenuLine::Item(MenuCommand::Open)]);
    assert_eq!(desk.pick(MenuCommand::Open), Some(ShellAction::OpenTrash));
}

#[test]
fn a_full_trash_empties_once_asked() {
    let mut desk = Desk::new(Theme::default(), trash_items(true));
    desk.right_click(desk.icon(0));
    assert_eq!(
        desk.lines(),
        [
            MenuLine::Item(MenuCommand::Open),
            MenuLine::Divider,
            MenuLine::Item(MenuCommand::EmptyTrash),
        ]
    );
    assert!(MenuCommand::EmptyTrash.danger());
    assert_eq!(desk.pick(MenuCommand::EmptyTrash), None, "asks first");
    assert_eq!(
        desk.lines(),
        [
            MenuLine::Caption("Permanently delete everything in the Trash?".to_owned()),
            MenuLine::Divider,
            MenuLine::Item(MenuCommand::ConfirmEmptyTrash),
            MenuLine::Item(MenuCommand::Cancel),
        ]
    );
    assert_eq!(
        desk.lit(),
        Some(MenuLine::Item(MenuCommand::ConfirmEmptyTrash))
    );
    assert_eq!(desk.pick(MenuCommand::Cancel), None);
    assert!(desk.wm.context_menu().is_none());
    desk.right_click(desk.icon(0));
    desk.pick(MenuCommand::EmptyTrash);
    assert_eq!(desk.key("Enter"), Some(ShellAction::EmptyTrash));
}

/// Moves the pointer to `x`, `y` a frame after the last move.
fn glide(desk: &mut Desk, now: &mut Instant, (x, y): (i32, i32)) {
    *now += Duration::from_millis(16);
    let (x, y) = (u16::try_from(x).expect("x"), u16::try_from(y).expect("y"));
    desk.wm
        .handle_input(&InputEvent::PointerMove { x, y }, *now);
}

/// On its way from `Open with` to a lower app, diagonally across the
/// items under it, the pointer keeps the submenu open; once it pauses,
/// the item it is on takes over.
#[test]
fn heading_diagonally_for_the_submenu_keeps_it_open_across_other_items() {
    let mut desk = handler_desk();
    desk.right_click(desk.icon(2));
    let trigger = desk.row(MenuCommand::OpenWith);
    let cut = desk.row(MenuCommand::Cut);
    let right = desk.wm.context_menu().expect("a menu").rect.right();
    let mut now = desk.now;
    glide(
        &mut desk,
        &mut now,
        (right - 24, trigger.y() + trigger.height() / 2),
    );
    assert!(desk.open_with().is_open());
    glide(
        &mut desk,
        &mut now,
        (right - 12, cut.y() + cut.height() / 2),
    );
    assert!(
        desk.open_with().is_open(),
        "on its way, Cut doesn't shut it"
    );
    assert_eq!(desk.lit(), Some(MenuLine::Item(MenuCommand::OpenWith)));
    now += Duration::from_millis(400);
    glide(
        &mut desk,
        &mut now,
        (right - 13, cut.y() + cut.height() / 2),
    );
    assert!(!desk.open_with().is_open());
    assert_eq!(desk.lit(), Some(MenuLine::Item(MenuCommand::Cut)));
}

/// A context menu fades in rising into place, and fades out where it was
/// once closed.
#[test]
fn a_context_menu_fades_in_and_out() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.right_click(EMPTY);
    let start = desk.now;
    desk.wm.tick(start);
    desk.wm.tick(start + FAST / 2);
    let (_, shown) = desk.wm.drawn_context_menu().expect("fading in");
    assert!(shown > 0.0 && shown < 1.0, "{shown}");
    desk.wm.tick(start + FAST);
    assert_eq!(
        desk.wm.drawn_context_menu().map(|(_, shown)| shown),
        Some(1.0)
    );
    desk.key("Escape");
    assert!(desk.wm.context_menu().is_none());
    let later = desk.now;
    desk.wm.tick(later);
    desk.wm.tick(later + FAST / 2);
    let (_, fading) = desk.wm.drawn_context_menu().expect("fading out");
    assert!(fading > 0.0 && fading < 1.0, "{fading}");
    assert!(!desk.wm.tick(later + FAST));
    assert!(desk.wm.drawn_context_menu().is_none());
}

#[test]
fn icons_cut_or_copied_fade_while_cut_and_paste_shows_while_the_clipboard_holds_files() {
    let mut desk = Desk::new(Theme::default(), items());
    let paste = MenuLine::Item(MenuCommand::Paste);
    desk.right_click(EMPTY);
    assert!(!desk.lines().contains(&paste), "nothing to paste");
    desk.key("Escape");

    desk.click(desk.icon(2));
    let notes = vec!["notes.md".to_owned()];
    assert_eq!(
        desk.chord(&["ControlLeft"], "KeyX"),
        Some(ShellAction::DesktopCopy {
            names: notes.clone(),
            cut: true
        })
    );
    assert_eq!(
        desk.chord(&["ControlLeft"], "KeyC"),
        Some(ShellAction::DesktopCopy {
            names: notes.clone(),
            cut: false
        })
    );
    desk.right_click(desk.icon(2));
    assert_eq!(
        desk.pick(MenuCommand::Cut),
        Some(ShellAction::DesktopCopy {
            names: notes,
            cut: true
        })
    );

    // The compositor says what the clipboard holds: a cut from here fades.
    desk.wm.take_damage();
    desk.wm
        .set_clipboard_files(&[path("notes.md"), PathBuf::from("/elsewhere/a")], true);
    assert!(desk.wm.desktop_cut(2));
    assert!(!desk.wm.desktop_cut(3));
    assert!(!desk.wm.take_damage().is_empty(), "the faded icon draws");
    desk.right_click(EMPTY);
    assert!(desk.lines().contains(&paste));
    assert_eq!(
        desk.pick(MenuCommand::Paste),
        Some(ShellAction::DesktopPaste)
    );
    assert_eq!(
        desk.chord(&["ControlLeft"], "KeyV"),
        Some(ShellAction::DesktopPaste)
    );

    // Copied, nothing fades; emptied, Paste goes.
    desk.wm.set_clipboard_files(&[path("notes.md")], false);
    assert!(!desk.wm.desktop_cut(2));
    desk.wm.set_clipboard_files(&[], false);
    desk.right_click(EMPTY);
    assert!(!desk.lines().contains(&paste));
}
