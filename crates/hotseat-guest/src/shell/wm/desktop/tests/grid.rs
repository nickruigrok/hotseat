//! The desktop's grid: where icons sit and stay, selecting many, the
//! marquee, dragging icons and Start menu apps, and arranging them.

use std::collections::BTreeMap;
use std::time::Duration;

use hotseat_proto::{InputEvent, MouseButton, Theme};

use super::{Desk, EMPTY, IN_WINDOW, app, item, items};
use crate::damage::Rect;
use crate::shell::desktop::{DesktopItem, DesktopKind, DesktopLayout, TRASH_ITEM_NAME};
use crate::shell::wm::{
    DESKTOP_TILE_HEIGHT, DESKTOP_TILE_WIDTH, DRAG_THRESHOLD, DropMark, MenuCommand, ShellAction,
    SortKey,
};
use crate::ui::icons::Glyph;

impl Desk {
    /// Presses at `from`, moves past the drag threshold and on to `to`,
    /// and lets go there; what the release did.
    fn drag(&mut self, from: (i32, i32), to: (i32, i32)) -> Option<ShellAction> {
        self.drag_to(from, to);
        self.release(to)
    }

    /// Presses at `from` and moves to `to`, still held.
    fn drag_to(&mut self, from: (i32, i32), to: (i32, i32)) {
        let at = |(x, y): (i32, i32)| (u16::try_from(x).expect("x"), u16::try_from(y).expect("y"));
        let button = MouseButton::Left;
        let (x, y) = at(from);
        self.input(&InputEvent::PointerDown { x, y, button });
        let (x, y) = at((i32::midpoint(from.0, to.0), i32::midpoint(from.1, to.1)));
        self.input(&InputEvent::PointerMove { x, y });
        let (x, y) = at(to);
        self.input(&InputEvent::PointerMove { x, y });
    }

    fn release(&mut self, (x, y): (i32, i32)) -> Option<ShellAction> {
        let (x, y) = (u16::try_from(x).expect("x"), u16::try_from(y).expect("y"));
        let button = MouseButton::Left;
        self.input(&InputEvent::PointerUp { x, y, button })
    }

    /// A click at `at` while `modifier` is held.
    fn click_with(&mut self, modifier: &str, at: (i32, i32)) -> Option<ShellAction> {
        let code = modifier.to_owned();
        self.input(&InputEvent::KeyDown {
            keysym: 0,
            code: code.clone(),
        });
        let action = self.click(at);
        self.input(&InputEvent::KeyUp { keysym: 0, code });
        action
    }

    /// The middle of the cell `column`, `row`, from the first icon's,
    /// which sits in the first cell.
    fn cell(&self, column: i32, row: i32) -> (i32, i32) {
        let first = self.wm.desktop_tile(0).expect("a tile");
        (
            first.x() + column * (DESKTOP_TILE_WIDTH + super::DESKTOP_GAP) + first.width() / 2,
            first.y() + row * (DESKTOP_TILE_HEIGHT + super::DESKTOP_GAP) + 20,
        )
    }

    /// The selected icons' names, in their order on the grid.
    fn selection(&self) -> Vec<&str> {
        self.wm.desktop_selection()
    }

    fn index(&self, name: &str) -> usize {
        self.wm
            .desktop_items()
            .iter()
            .position(|item| item.name == name)
            .expect("listed")
    }

    /// Whether the icon called `name` shows in the cell `column`, `row`.
    fn shows_at(&self, name: &str, column: i32, row: i32) -> bool {
        let (x, y) = self.cell(column, row);
        self.wm
            .desktop_tile(self.index(name))
            .is_some_and(|tile| tile.contains(x, y))
    }

    /// Ticks the animations until they all end, at most a second.
    fn settle(&mut self) {
        for _ in 0..60 {
            self.now += Duration::from_millis(16);
            if !self.wm.tick(self.now) {
                return;
            }
        }
        panic!("the animations never ended");
    }
}

fn layout(slots: &[(&str, [u16; 2])]) -> DesktopLayout {
    DesktopLayout {
        slots: slots
            .iter()
            .map(|&(name, cell)| (name.to_owned(), cell))
            .collect::<BTreeMap<_, _>>(),
        pinned_apps: Vec::new(),
    }
}

/// The Trash, then `items`.
fn with_trash() -> Vec<DesktopItem> {
    let mut all = vec![DesktopItem::trash(false)];
    all.extend(items());
    all
}

#[test]
fn icons_keep_their_cells_and_new_ones_take_the_first_free_one() {
    let mut desk = Desk::new(Theme::default(), Vec::new());
    desk.wm
        .set_desktop_layout(layout(&[("notes.md", [3, 2]), ("gone.txt", [0, 1])]));
    desk.wm.set_desktop(super::DIR.into(), with_trash());
    // The Trash first, then down the first column around what has a cell.
    assert!(desk.shows_at(TRASH_ITEM_NAME, 0, 0));
    assert!(desk.shows_at("Projects", 0, 1));
    assert!(desk.shows_at("editor.desktop", 0, 2));
    assert!(desk.shows_at("photo.png", 0, 3));
    assert!(desk.shows_at("notes.md", 3, 2));
    assert_eq!(desk.wm.take_desktop_layout(), None, "nothing arranged yet");

    let mut more = with_trash();
    more.insert(2, item("new.txt", DesktopKind::File(Glyph::Text)));
    desk.wm.set_desktop(super::DIR.into(), more.clone());
    assert!(desk.shows_at("new.txt", 0, 4), "after the others");
    assert!(desk.shows_at("notes.md", 3, 2), "placed icons stay");

    // A screen too short for its row shows it elsewhere, and keeps its
    // cell for when the screen grows again.
    desk.wm.resize_viewport(1280, 300);
    assert!(!desk.shows_at("notes.md", 3, 2));
    assert!(desk.wm.desktop_tile(desk.index("notes.md")).is_some());
    desk.wm.resize_viewport(1280, 800);
    assert!(desk.shows_at("notes.md", 3, 2));

    // Once arranged, the cells are saved, of the icons there are.
    desk.drag(desk.cell(0, 4), desk.cell(2, 0));
    let saved = desk.wm.take_desktop_layout().expect("arranged");
    assert_eq!(saved.slots.get("new.txt"), Some(&[2, 0]));
    assert_eq!(saved.slots.get("notes.md"), Some(&[3, 2]));
    assert_eq!(saved.slots.get("gone.txt"), None, "pruned");
    assert_eq!(saved.slots.len(), more.len());
    assert_eq!(desk.wm.take_desktop_layout(), None, "taken once");
}

#[test]
fn ctrl_shift_and_ctrl_a_select_many_and_delete_moves_them_to_the_trash() {
    let mut desk = Desk::new(Theme::default(), with_trash());
    desk.click(desk.icon(1));
    assert_eq!(desk.selection(), ["Projects"]);
    desk.click_with("ControlLeft", desk.icon(3));
    assert_eq!(desk.selection(), ["Projects", "notes.md"]);
    desk.click_with("ControlLeft", desk.icon(1));
    assert_eq!(desk.selection(), ["notes.md"], "toggled off");
    // Shift selects from the icon last clicked.
    desk.click_with("ShiftLeft", desk.icon(3));
    assert_eq!(desk.selection(), ["Projects", "editor.desktop", "notes.md"]);
    // A plain click on one of them keeps them for a drag, then selects
    // only it.
    desk.click(desk.icon(2));
    assert_eq!(desk.selection(), ["editor.desktop"]);
    assert_eq!(desk.chord(&["ControlLeft"], "KeyA"), None);
    assert_eq!(desk.selection().len(), 5);
    assert_eq!(
        desk.key("Delete"),
        Some(ShellAction::DesktopTrash(
            ["Projects", "editor.desktop", "notes.md", "photo.png"]
                .map(str::to_owned)
                .to_vec()
        )),
        "never the Trash"
    );
    assert_eq!(
        desk.chord(&["ShiftLeft"], "Delete"),
        Some(ShellAction::DesktopDelete(
            ["Projects", "editor.desktop", "notes.md", "photo.png"]
                .map(str::to_owned)
                .to_vec()
        ))
    );
    // A click around the icons clears the selection.
    desk.click(EMPTY);
    assert_eq!(desk.selection(), Vec::<&str>::new());
}

#[test]
fn a_marquee_selects_the_icons_it_touches() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.click(desk.icon(3));
    let corner = desk.wm.desktop_tile(1).expect("a tile");
    desk.drag_to(EMPTY, (corner.x() + 10, corner.y() + 10));
    let marquee = desk.wm.desktop_marquee().expect("drawn");
    assert_eq!((marquee.right(), marquee.bottom()), EMPTY);
    assert_eq!(
        desk.selection(),
        ["editor.desktop", "notes.md"],
        "not before it"
    );
    desk.release((corner.x() + 10, corner.y() + 10));
    assert_eq!(desk.wm.desktop_marquee(), None);
    assert_eq!(desk.selection(), ["editor.desktop", "notes.md"]);

    // With Ctrl, it adds to the selection.
    desk.click(desk.icon(0));
    desk.input(&InputEvent::KeyDown {
        keysym: 0,
        code: "ControlLeft".to_owned(),
    });
    let last = desk.wm.desktop_tile(3).expect("a tile");
    desk.drag(EMPTY, (last.x() + 10, last.bottom() - 10));
    assert_eq!(desk.selection(), ["Projects", "notes.md", "photo.png"]);
}

#[test]
fn icons_dragged_to_a_cell_land_there_and_glide_into_it() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.click(desk.icon(2));
    desk.click_with("ControlLeft", desk.icon(3));
    desk.drag_to(desk.icon(2), desk.cell(4, 1));
    let ghost = desk.wm.drag_ghost().expect("carried");
    assert_eq!(ghost.count, 2);
    assert!(ghost.rect.contains(desk.cell(4, 1).0, desk.cell(4, 1).1));
    assert!(desk.wm.desktop_dragged(2) && !desk.wm.desktop_dragged(0));
    assert_eq!(desk.wm.cursor(), "grabbing");
    let Some(DropMark::Slot(slot)) = desk.wm.desktop_drop_mark() else {
        panic!("a slot");
    };
    assert!(slot.contains(desk.cell(4, 1).0, desk.cell(4, 1).1));

    assert_eq!(desk.release(desk.cell(4, 1)), None);
    assert_eq!(desk.wm.drag_ghost(), None);
    assert_eq!(desk.wm.desktop_drop_mark(), None);
    // The one pressed where it was dropped, the other in the next free
    // cell, gliding there.
    assert!(desk.shows_at("notes.md", 4, 1));
    assert!(desk.shows_at("photo.png", 4, 2));
    let index = desk.index("photo.png");
    assert_ne!(
        desk.wm.desktop_drawn_tile(index),
        desk.wm.desktop_tile(index)
    );
    assert!(desk.wm.has_active_animations());
    desk.settle();
    assert_eq!(
        desk.wm.desktop_drawn_tile(index),
        desk.wm.desktop_tile(index)
    );
    assert!(!desk.wm.has_active_animations(), "idle once settled");
    let saved = desk.wm.take_desktop_layout().expect("arranged");
    assert_eq!(saved.slots.get("notes.md"), Some(&[4, 1]));

    // Dropped back onto icons it carries, it lands under the pointer;
    // onto a file, nothing happens.
    desk.drag(desk.cell(4, 2), desk.cell(4, 1));
    assert!(desk.shows_at("photo.png", 4, 1));
    desk.drag_to(desk.cell(4, 1), desk.icon(1));
    assert_eq!(desk.wm.cursor(), "no-drop");
    assert_eq!(desk.release(desk.icon(1)), None);
    assert!(desk.shows_at("photo.png", 4, 1));
}

#[test]
fn icons_dragged_onto_a_folder_the_trash_or_a_window_go_there() {
    let mut desk = Desk::new(Theme::default(), with_trash());
    desk.click(desk.icon(3));
    desk.click_with("ControlLeft", desk.icon(4));
    desk.drag_to(desk.icon(3), desk.icon(1));
    let ring = desk.wm.desktop_tile(1).expect("a tile");
    assert_eq!(desk.wm.desktop_drop_mark(), Some(DropMark::Ring(ring)));
    assert_eq!(
        desk.release(desk.icon(1)),
        Some(ShellAction::DesktopMoveInto {
            names: ["notes.md", "photo.png"].map(str::to_owned).to_vec(),
            folder: "Projects".to_owned(),
        })
    );

    desk.click(desk.icon(3));
    assert_eq!(
        desk.drag(desk.icon(3), desk.icon(0)),
        Some(ShellAction::DesktopTrash(vec!["notes.md".to_owned()]))
    );

    // The Trash itself only moves among the cells.
    desk.click(desk.icon(0));
    desk.drag_to(desk.icon(0), desk.icon(1));
    assert_eq!(desk.wm.cursor(), "no-drop");
    assert_eq!(desk.release(desk.icon(1)), None);

    desk.window_on_the_right();
    desk.click(desk.icon(3));
    desk.click_with("ControlLeft", desk.icon(0));
    desk.drag_to(desk.icon(3), IN_WINDOW);
    assert_eq!(desk.wm.cursor(), "copy");
    assert_eq!(
        desk.release(IN_WINDOW),
        Some(ShellAction::DesktopDropOnWindow {
            x: IN_WINDOW.0,
            y: IN_WINDOW.1,
            names: vec!["notes.md".to_owned()],
        }),
        "never the Trash"
    );
}

#[test]
fn a_shortcut_dropped_on_the_taskbar_pins_its_app_and_stays_on_the_desktop() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.wm.set_apps(vec![
        app("editor", "Text Editor"),
        app("calc", "Calculator"),
    ]);
    let layout = desk.wm.taskbar_layout().expect("taskbar");
    let bar = layout.bar;
    let on_bar = (bar.x() + 600, bar.y() + bar.height() / 2);
    desk.click(desk.icon(1));
    desk.drag_to(desk.icon(1), on_bar);
    let mark = desk.wm.taskbar_pin_mark().expect("marked");
    assert!(bar.contains(mark.x(), mark.y()));
    assert_eq!(desk.wm.cursor(), "copy");
    assert_eq!(desk.release(on_bar), None, "the shortcut stays");
    assert_eq!(desk.wm.pinned_apps(), ["editor"]);
    assert_eq!(desk.wm.toast(), Some("Pinned Text Editor"));
    assert_eq!(desk.wm.taskbar_pin_mark(), None);
    assert_eq!(desk.wm.desktop_items()[1].name, "editor.desktop");

    // Over the tray, nothing is pinned.
    let clock = layout.clock.expect("the clock");
    let tray = (clock.x() + 2, clock.y() + 2);
    desk.click(desk.icon(1));
    desk.drag_to(desk.icon(1), tray);
    assert_eq!(desk.wm.taskbar_pin_mark(), None);
    assert_eq!(desk.wm.cursor(), "no-drop");
    assert_eq!(desk.release(tray), None);

    // A file, a shortcut carried with another icon, or one to an app not
    // installed, isn't pinned.
    desk.click(desk.icon(2));
    desk.drag_to(desk.icon(2), on_bar);
    assert_eq!(desk.wm.taskbar_pin_mark(), None);
    assert_eq!(desk.release(on_bar), None);
    desk.click(desk.icon(1));
    desk.click_with("ControlLeft", desk.icon(2));
    desk.drag_to(desk.icon(1), on_bar);
    assert_eq!(desk.wm.taskbar_pin_mark(), None);
    assert_eq!(desk.release(on_bar), None);
    desk.wm.set_apps(vec![app("calc", "Calculator")]);
    desk.click(desk.icon(1));
    desk.drag_to(desk.icon(1), on_bar);
    assert_eq!(desk.wm.taskbar_pin_mark(), None);
    assert_eq!(desk.release(on_bar), None);
    assert_eq!(desk.wm.pinned_apps(), ["editor"]);
}

#[test]
fn a_start_menu_app_dragged_to_the_desktop_gets_a_shortcut_in_that_cell() {
    let mut desk = Desk::new(Theme::default(), items());
    let calculator = app("calc", "Calculator");
    desk.wm.set_apps(vec![calculator.clone()]);
    let launcher = desk.wm.taskbar_layout().expect("taskbar").launcher;
    desk.click((launcher.x() + 4, launcher.y() + 4));
    let tile = desk
        .wm
        .launcher_menu_layout()
        .expect("open")
        .item(0)
        .expect("a tile");
    let target = desk.cell(3, 2);
    desk.drag_to((tile.x() + 10, tile.y() + 10), target);
    assert!(desk.wm.launcher_menu().is_none(), "the Start menu closed");
    assert_eq!(desk.wm.drag_ghost().expect("carried").count, 1);
    assert_eq!(desk.wm.cursor(), "copy");
    assert_eq!(
        desk.release(target),
        Some(ShellAction::AddToDesktop {
            app: calculator,
            at: Some((3, 2)),
        })
    );
    // The compositor writes it and lists the folder again: it lands there.
    let mut listed = items();
    listed.push(item(
        "calc.desktop",
        DesktopKind::Shortcut(Box::new(app("calc", "Calculator"))),
    ));
    desk.wm.set_desktop(super::DIR.into(), listed);
    desk.wm.place_desktop_item("calc.desktop", (3, 2));
    assert!(desk.shows_at("calc.desktop", 3, 2));

    // Released over the Start button, nothing is added.
    desk.click((launcher.x() + 4, launcher.y() + 4));
    let tile = desk
        .wm
        .launcher_menu_layout()
        .expect("open")
        .item(0)
        .expect("a tile");
    desk.drag_to((tile.x() + 10, tile.y() + 10), target);
    let bar = (launcher.x() + 4, launcher.y() + 4);
    desk.hover(bar);
    assert_eq!(desk.wm.desktop_drop_mark(), None);
    assert_eq!(desk.wm.cursor(), "no-drop");
    assert_eq!(desk.release(bar), None);
}

#[test]
fn sort_by_and_clean_up_pack_the_icons_trash_first_and_glide_them() {
    let mut sized = with_trash();
    for (item, (size, modified)) in
        sized
            .iter_mut()
            .skip(1)
            .zip([(0, 5), (0, 9), (30, 7), (900, 1)])
    {
        item.size = size;
        item.modified = modified;
    }
    let mut desk = Desk::new(Theme::default(), sized);
    desk.drag(desk.icon(0), desk.cell(5, 3));
    desk.drag(desk.icon(3), desk.cell(2, 0));
    desk.wm.take_desktop_layout();
    let sort = |desk: &mut Desk, key: SortKey| {
        desk.right_click(EMPTY);
        desk.pick(MenuCommand::SortBy);
        let index = SortKey::ALL
            .iter()
            .position(|&each| each == key)
            .expect("listed");
        let row = desk
            .wm
            .context_menu()
            .and_then(|menu| menu.submenu_item(index))
            .expect("a row");
        desk.click((row.x() + 10, row.y() + row.height() / 2));
        assert!(desk.wm.context_menu().is_none());
    };
    let column = |desk: &Desk| -> Vec<String> {
        (0..5)
            .map(|row| {
                let name = (0..5)
                    .find(|&index| {
                        let (x, y) = desk.cell(0, row);
                        desk.wm
                            .desktop_tile(index)
                            .is_some_and(|tile| tile.contains(x, y))
                    })
                    .expect("packed");
                desk.wm.desktop_items()[name].name.clone()
            })
            .collect()
    };

    sort(&mut desk, SortKey::Size);
    assert!(desk.wm.has_active_animations(), "they glide");
    desk.settle();
    assert_eq!(
        column(&desk),
        [
            TRASH_ITEM_NAME,
            "Projects",
            "editor.desktop",
            "photo.png",
            "notes.md"
        ]
    );
    assert!(desk.wm.take_desktop_layout().is_some(), "saved");
    sort(&mut desk, SortKey::Modified);
    assert_eq!(
        column(&desk),
        [
            TRASH_ITEM_NAME,
            "Projects",
            "editor.desktop",
            "notes.md",
            "photo.png"
        ]
    );
    sort(&mut desk, SortKey::Name);
    assert_eq!(
        column(&desk),
        [
            TRASH_ITEM_NAME,
            "Projects",
            "editor.desktop",
            "notes.md",
            "photo.png"
        ]
    );

    // Clean up packs them in their order on the grid.
    desk.drag(desk.cell(0, 1), desk.cell(3, 0));
    desk.drag(desk.cell(0, 4), desk.cell(1, 0));
    desk.right_click(EMPTY);
    desk.pick(MenuCommand::CleanUp);
    assert_eq!(
        column(&desk),
        [
            TRASH_ITEM_NAME,
            "editor.desktop",
            "notes.md",
            "photo.png",
            "Projects"
        ]
    );
}

#[test]
fn a_rename_copies_cuts_and_pastes_through_the_clipboard() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.click(desk.icon(2));
    desk.key("F2");
    assert_eq!(
        desk.chord(&["ControlLeft"], "KeyC"),
        Some(ShellAction::CopyText("notes".to_owned()))
    );
    let (_, _, text) = desk.wm.desktop_rename().expect("still renaming");
    assert_eq!(text.text(), "notes.md");
    assert_eq!(
        desk.chord(&["ControlLeft"], "KeyX"),
        Some(ShellAction::CopyText("notes".to_owned()))
    );
    let (_, _, text) = desk.wm.desktop_rename().expect("still renaming");
    assert_eq!(text.text(), ".md");
    assert_eq!(
        desk.chord(&["ControlLeft"], "KeyC"),
        None,
        "nothing selected"
    );
    assert_eq!(
        desk.chord(&["ControlLeft"], "KeyV"),
        Some(ShellAction::PasteIntoRename)
    );
    desk.wm.paste_into_desktop_rename("draft");
    assert_eq!(
        desk.key("Enter"),
        Some(ShellAction::DesktopRename {
            from: "notes.md".to_owned(),
            to: "draft.md".to_owned(),
        })
    );
}

impl Desk {
    /// Opens the Start menu and carries its first app to `to`, still held.
    fn carry_start_menu_app(&mut self, to: (i32, i32)) {
        let launcher = self.wm.taskbar_layout().expect("taskbar").launcher;
        self.click((launcher.x() + 4, launcher.y() + 4));
        let tile = self
            .wm
            .launcher_menu_layout()
            .expect("open")
            .item(0)
            .expect("a tile");
        self.drag_to((tile.x() + 10, tile.y() + 10), to);
    }

    /// Whether what was drawn since the last look redraws all of `rect`.
    fn redraws(&mut self, rect: Rect) -> bool {
        self.wm
            .take_damage()
            .iter()
            .any(|damage| damage.intersect(rect) == Some(rect))
    }
}

#[test]
fn a_start_menu_app_held_over_an_icon_marks_the_free_cell_it_lands_in() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.wm.set_apps(vec![app("calc", "Calculator")]);
    // Over the shortcut in the first column's second cell: the first free
    // cell from there is below the photo.
    let over = desk.icon(1);
    desk.carry_start_menu_app(over);
    let Some(DropMark::Slot(slot)) = desk.wm.desktop_drop_mark() else {
        panic!("a slot");
    };
    assert!(slot.contains(desk.cell(0, 4).0, desk.cell(0, 4).1));
    let Some(ShellAction::AddToDesktop { at: Some(cell), .. }) = desk.release(over) else {
        panic!("a shortcut");
    };
    let mut listed = items();
    listed.push(item(
        "calc.desktop",
        DesktopKind::Shortcut(Box::new(app("calc", "Calculator"))),
    ));
    desk.wm.set_desktop(super::DIR.into(), listed);
    desk.wm.place_desktop_item("calc.desktop", cell);
    assert!(desk.shows_at("calc.desktop", 0, 4), "where it was marked");
}

#[test]
fn escape_cancels_a_drag_on_the_desktop_and_reaches_no_window() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.wm.set_apps(vec![app("calc", "Calculator")]);

    // Icons carried stay where they were.
    desk.click(desk.icon(2));
    desk.drag_to(desk.icon(2), desk.cell(4, 1));
    assert!(desk.wm.desktop_drop_mark().is_some());
    assert_eq!(desk.key("Escape"), None);
    assert!(desk.wm.drag.is_none());
    assert_eq!(desk.wm.drag_ghost(), None);
    assert_eq!(desk.wm.desktop_drop_mark(), None);
    assert_eq!(desk.wm.cursor(), "default");
    assert_eq!(desk.release(desk.cell(4, 1)), None);
    assert!(desk.shows_at("notes.md", 0, 2));

    // A marquee ends where it was.
    desk.drag_to(EMPTY, desk.icon(3));
    assert!(desk.wm.desktop_marquee().is_some());
    assert_eq!(desk.key("Escape"), None);
    assert!(desk.wm.drag.is_none());
    assert_eq!(desk.wm.desktop_marquee(), None);
    desk.release(desk.icon(3));

    // A Start menu app carried over the desktop drops, though a window
    // has the focus.
    let window = desk.window_on_the_right();
    desk.carry_start_menu_app(desk.cell(3, 2));
    assert_eq!(desk.wm.focused(), Some(window));
    assert!(desk.wm.drag_ghost().is_some());
    assert_eq!(desk.key("Escape"), None, "never the window's");
    assert!(desk.wm.drag.is_none());
    assert_eq!(desk.wm.drag_ghost(), None);
    assert_eq!(desk.wm.desktop_drop_mark(), None);
    assert_eq!(desk.release(desk.cell(3, 2)), None, "nothing added");
}

#[test]
fn a_resize_mid_drag_clears_its_drop_mark() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.click(desk.icon(2));
    desk.drag_to(desk.icon(2), desk.cell(4, 1));
    let Some(mark) = desk.wm.desktop_drop_mark() else {
        panic!("a mark");
    };
    desk.wm.take_damage();
    desk.wm.resize_viewport(1024, 768);
    assert!(desk.wm.drag.is_none());
    assert_eq!(desk.wm.desktop_drop_mark(), None);
    let (DropMark::Slot(slot) | DropMark::Ring(slot)) = mark;
    assert!(desk.redraws(slot), "the mark is drawn away");
}

#[test]
fn icons_fade_where_they_were_as_soon_as_a_drag_takes_them() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.click(desk.icon(2));
    desk.click_with("ControlLeft", desk.icon(3));
    let (x, y) = desk.icon(2);
    let button = MouseButton::Left;
    let at = |value: i32| u16::try_from(value).expect("on screen");
    desk.input(&InputEvent::PointerDown {
        x: at(x),
        y: at(y),
        button,
    });
    desk.wm.take_damage();
    // Just past the threshold: the other icon carried is far from the
    // ghost, yet redrawn faded.
    desk.input(&InputEvent::PointerMove {
        x: at(x + DRAG_THRESHOLD + 1),
        y: at(y),
    });
    assert!(desk.wm.desktop_dragged(3));
    let other = desk.wm.desktop_tile(3).expect("a tile");
    assert!(desk.redraws(other));
}

#[test]
fn a_drag_whose_icon_goes_ends() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.click(desk.icon(2));
    desk.drag_to(desk.icon(2), desk.cell(4, 1));
    let ghost = desk.wm.drag_ghost().expect("carried").rect;
    desk.wm.take_damage();
    let left: Vec<DesktopItem> = items()
        .into_iter()
        .filter(|item| item.name != "notes.md")
        .collect();
    desk.wm.set_desktop(super::DIR.into(), left);
    assert!(desk.wm.drag.is_none());
    assert_eq!(desk.wm.drag_ghost(), None);
    assert_eq!(desk.wm.desktop_drop_mark(), None);
    assert!(desk.redraws(ghost), "the ghost is drawn away");
    assert_eq!(desk.release(desk.cell(4, 1)), None);
}

#[test]
fn moving_a_dragged_ghost_damages_both_old_and_new_positions() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.click(desk.icon(2));
    desk.drag_to(desk.icon(2), desk.cell(3, 1));
    let before = desk.wm.drag_ghost().expect("ghost before move").rect;
    desk.wm.take_damage();
    let (nx, ny) = desk.cell(5, 2);
    desk.input(&InputEvent::PointerMove {
        x: u16::try_from(nx).expect("x"),
        y: u16::try_from(ny).expect("y"),
    });
    let after = desk.wm.drag_ghost().expect("ghost after move").rect;
    assert_ne!(before, after);
    let damage = desk.wm.take_damage();
    assert!(
        damage.iter().any(|area| area.intersect(before).is_some()),
        "old ghost {before:?} must be damaged in {damage:?}"
    );
    assert!(
        damage.iter().any(|area| area.intersect(after).is_some()),
        "new ghost {after:?} must be damaged in {damage:?}"
    );
}

#[test]
fn dragging_one_icon_on_a_short_screen_preserves_other_saved_slots() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.click(desk.icon(2));
    desk.drag_to(desk.icon(2), desk.cell(0, 5));
    desk.release(desk.cell(0, 5));
    let saved = desk.wm.desktop_tile(2).expect("placed at row 5");

    // Shrink screen so row 5 temporarily reflows, drag an unrelated icon,
    // then restore full height: the unmoved icon must return to row 5.
    desk.wm.resize_viewport(1280, 320);
    assert_ne!(desk.wm.desktop_tile(2), Some(saved));
    desk.click(desk.icon(3));
    desk.drag_to(desk.icon(3), desk.cell(4, 0));
    desk.release(desk.cell(4, 0));

    desk.wm.resize_viewport(1280, 800);
    assert_eq!(desk.wm.desktop_tile(2), Some(saved));
}

#[test]
fn renaming_a_placed_icon_keeps_it_in_its_cell_after_refresh() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.click(desk.icon(2));
    desk.drag_to(desk.icon(2), desk.cell(4, 2));
    desk.release(desk.cell(4, 2));
    let placed = desk.wm.desktop_tile(2).expect("placed tile");

    let mut renamed = items();
    renamed[2].name = "renamed.md".to_owned();
    desk.wm.set_desktop(super::DIR.into(), renamed);
    desk.wm.rename_desktop_slot("notes.md", "renamed.md");
    assert_eq!(desk.wm.desktop_tile(2), Some(placed));
}

#[test]
fn a_marquee_selection_supports_enter_and_f2() {
    let mut desk = Desk::new(Theme::default(), items());
    let tile = desk.wm.desktop_tile(2).expect("notes tile");
    let start = (tile.right() + 20, tile.y() + tile.height() / 2);
    let end = (tile.x() + 10, tile.y() + tile.height() / 2);
    desk.drag_to(start, end);
    desk.release(end);
    assert_eq!(desk.wm.desktop_selected(), Some(2));
    assert_eq!(
        desk.key("Enter"),
        Some(ShellAction::OpenDesktopFile(super::path("notes.md")))
    );
    desk.key("F2");
    assert!(desk.wm.desktop_rename().is_some());
}

#[test]
fn an_open_quick_look_follows_the_desktops_selection() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.click(desk.icon(3));
    assert_eq!(desk.wm.take_deferred_action(), None, "none open");
    let look = desk.wm.add_window("photo.png");
    desk.wm.set_app_id(look, crate::preview_app::APP_ID);
    let follows = |name: &str| Some(ShellAction::FollowSelection(super::path(name)));
    desk.click(desk.icon(2));
    assert_eq!(desk.wm.take_deferred_action(), follows("notes.md"));
    desk.key("Home");
    assert_eq!(desk.wm.take_deferred_action(), follows("Projects"));
    desk.key("End");
    assert_eq!(desk.wm.take_deferred_action(), follows("photo.png"));
    desk.key("End");
    assert_eq!(desk.wm.take_deferred_action(), None, "nothing moved");
    // Not a shortcut, or two files at once.
    desk.click(desk.icon(1));
    desk.chord(&["ControlLeft"], "KeyA");
    assert_eq!(desk.wm.take_deferred_action(), None);
}

#[test]
fn space_shows_the_one_file_or_folder_selected_in_quick_look() {
    let mut desk = Desk::new(Theme::default(), items());
    desk.click(desk.icon(3));
    assert_eq!(
        desk.key("Space"),
        Some(ShellAction::Preview(super::path("photo.png")))
    );
    desk.click(desk.icon(0));
    assert_eq!(
        desk.key("Space"),
        Some(ShellAction::Preview(super::path("Projects")))
    );
    // Not a shortcut, two files at once, or while renaming.
    desk.click(desk.icon(1));
    assert_eq!(desk.key("Space"), None);
    desk.click(desk.icon(2));
    desk.chord(&["ControlLeft"], "KeyA");
    assert_eq!(desk.key("Space"), None);
    desk.click(desk.icon(2));
    desk.key("F2");
    assert_eq!(desk.key("Space"), None);
    assert!(desk.wm.desktop_rename().is_some());
}
