//! A file's `Open with` submenu, the same on the desktop and in Files: the
//! apps that open the file, each with its icon, its default first and marked, and, when there
//! is a choice, `Change default…`, which turns the submenu in place into a
//! pick of the file's default app, the current one checked.
//!
//! Each place keeps one beside its menu and draws its [`OpenWith::entries`]
//! with [`super::widgets::Ui::submenu`]; this keeps what it says and what
//! choosing a line does.

use std::path::Path;
use std::time::{Duration, Instant};

use super::icons::AppIcon;
use super::widgets::{
    MENU_PADDING, MenuEntry, MenuItem, menu_content_height, menu_heights, menu_step,
};
use crate::damage::Rect;
use crate::mime::FileHandler;

/// How soon after its last move the pointer must move again to still be on
/// its way to an open submenu.
const AIM_GRACE: Duration = Duration::from_millis(180);

/// The pointer on its way from a menu to its open submenu: while it moves
/// toward the submenu, diagonally across other items, they don't shut it.
/// If the pointer pauses over another item instead of reaching the submenu,
/// [`Self::take_expired`] releases that held point once [`AIM_GRACE`] elapses.
#[derive(Debug, Clone, Copy, Default)]
pub struct SubmenuAim {
    /// Where the pointer last moved over the menu, and when.
    last: Option<((i32, i32), Instant)>,
    /// A held pointer position waiting for [`AIM_GRACE`] to expire if the
    /// pointer stops moving before reaching the submenu.
    held: Option<((i32, i32), Instant)>,
}

impl SubmenuAim {
    /// Whether the pointer moving to `to` at `now` is on its way from where
    /// it last moved to `submenu`: within the triangle from there to the
    /// submenu's near edge, and within [`AIM_GRACE`] of that move. It
    /// remembers `to` either way.
    pub fn heads_for(&mut self, to: (i32, i32), submenu: Rect, now: Instant) -> bool {
        let Some((from, at)) = self.last.replace((to, now)) else {
            self.held = None;
            return false;
        };
        if now.saturating_duration_since(at) > AIM_GRACE {
            self.held = None;
            return false;
        }
        let edge = if submenu.x() >= from.0 {
            submenu.x()
        } else {
            submenu.right()
        };
        let heading = in_triangle(to, [from, (edge, submenu.y()), (edge, submenu.bottom())]);
        self.held = heading.then_some((to, now + AIM_GRACE));
        heading
    }

    /// Whether a hover update is held waiting for [`AIM_GRACE`] to elapse.
    #[must_use]
    pub const fn is_holding(&self) -> bool {
        self.held.is_some()
    }

    /// Returns and clears the held pointer position once [`AIM_GRACE`] has
    /// elapsed without the pointer reaching the submenu.
    pub fn take_expired(&mut self, now: Instant) -> Option<(i32, i32)> {
        let (point, deadline) = self.held?;
        if now < deadline {
            return None;
        }
        self.reset();
        Some(point)
    }

    /// Remembers that the pointer stood at `at` at `now`, where a move
    /// toward the submenu just opened starts.
    pub fn start(&mut self, at: (i32, i32), now: Instant) {
        self.last = Some((at, now));
        self.held = None;
    }

    /// Forgets where the pointer was, as the submenu shut.
    pub fn reset(&mut self) {
        self.last = None;
        self.held = None;
    }
}

/// Whether `point` is inside the triangle `corners`, or on its edge.
fn in_triangle(point: (i32, i32), corners: [(i32, i32); 3]) -> bool {
    let side = |(ax, ay): (i32, i32), (bx, by): (i32, i32)| {
        (i64::from(bx) - i64::from(ax)) * (i64::from(point.1) - i64::from(ay))
            - (i64::from(by) - i64::from(ay)) * (i64::from(point.0) - i64::from(ax))
    };
    let [a, b, c] = corners;
    let sides = [side(a, b), side(b, c), side(c, a)];
    !(sides.iter().any(|&side| side < 0) && sides.iter().any(|&side| side > 0))
}

/// What the menu item that opens the submenu says.
pub const OPEN_WITH: &str = "Open with";
/// What marks the default app, and the item that picks another.
const DEFAULT: &str = "Default";
const CHANGE_DEFAULT: &str = "Change default…";

/// What choosing one of the submenu's apps does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// Opens the file once with the app, by its desktop file id.
    Open(String),
    /// Makes the app the default for files of the file's type.
    SetDefault(String),
}

/// A file's `Open with` submenu, shut until its menu's item is pointed at
/// or chosen.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenWith {
    /// The apps that open the file, its default first, and their icons.
    apps: Vec<(FileHandler, AppIcon)>,
    /// What the pick of a new default says above the apps.
    caption: String,
    open: bool,
    /// Whether it picks the file's default rather than opening the file.
    picking: bool,
    /// The lit line, by index: while one is, the keyboard is here.
    hovered: Option<usize>,
    /// How far down the submenu is scrolled when its lines exceed the window.
    scroll: i32,
}

impl OpenWith {
    /// The submenu for the file at `path`, which `apps` open, each with its
    /// icon, its default first; none when no app does.
    #[must_use]
    pub fn new(path: &Path, apps: Vec<(FileHandler, AppIcon)>) -> Option<Self> {
        let caption = path
            .extension()
            .and_then(|extension| extension.to_str())
            .map_or_else(
                || "Default app".to_owned(),
                |extension| format!("Default for .{}", extension.to_lowercase()),
            );
        (!apps.is_empty()).then_some(Self {
            apps,
            caption,
            open: false,
            picking: false,
            hovered: None,
            scroll: 0,
        })
    }

    /// Whether it is shown.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    /// Whether it picks the file's default rather than opening the file.
    #[must_use]
    pub const fn is_picking(&self) -> bool {
        self.picking
    }

    /// The lit line, by index.
    #[must_use]
    pub const fn hovered(&self) -> Option<usize> {
        self.hovered
    }

    /// How far down the submenu is scrolled.
    #[must_use]
    pub const fn scroll_offset(&self) -> i32 {
        self.scroll
    }

    /// Scrolls by `delta` pixels inside a card `card_height` tall; returns
    /// whether the offset changed.
    pub fn scroll(&mut self, delta: i32, card_height: i32) -> bool {
        let max = (menu_content_height(&self.heights()) - card_height).max(0);
        let next = self.scroll.saturating_add(delta).clamp(0, max);
        let changed = next != self.scroll;
        self.scroll = next;
        changed
    }

    /// Adjusts `scroll` so the lit line sits inside a card `card_height` tall.
    pub fn keep_hovered_in_view(&mut self, card_height: i32) {
        let heights = self.heights();
        let max = (menu_content_height(&heights) - card_height).max(0);
        self.scroll = self.scroll.clamp(0, max);
        let Some(index) = self.hovered else {
            return;
        };
        let Some(&row_height) = heights.get(index) else {
            return;
        };
        let top: i32 = heights.iter().take(index).sum();
        let bottom = top + row_height;
        let visible = (card_height - 2 * MENU_PADDING).max(0);
        if top < self.scroll {
            self.scroll = top.clamp(0, max);
        } else if bottom > self.scroll + visible {
            self.scroll = (bottom - visible).clamp(0, max);
        }
    }

    /// Whether the keyboard is in it: it is open with a line lit.
    #[must_use]
    pub const fn is_focused(&self) -> bool {
        self.open && self.hovered.is_some()
    }

    /// Shows it, still picking if it was; with its first item lit when
    /// opened from the `keyboard`, so the keys go to it, and else nothing,
    /// as the pointer is on its menu's item.
    pub fn open(&mut self, keyboard: bool) {
        if !self.open || keyboard {
            self.scroll = 0;
        }
        self.open = true;
        self.hovered = if keyboard {
            self.items().first().copied()
        } else {
            None
        };
    }

    /// Shuts it, giving up a pick in progress.
    pub fn close(&mut self) {
        self.open = false;
        self.picking = false;
        self.hovered = None;
        self.scroll = 0;
    }

    /// Lights line `index` when it is an item; off its items the lit one
    /// stays. Returns whether that changed anything.
    pub fn hover(&mut self, index: usize) -> bool {
        if self.hovered == Some(index) || !self.items().contains(&index) {
            return false;
        }
        self.hovered = Some(index);
        true
    }

    /// Lights the item after or before the lit one.
    pub fn step(&mut self, down: bool) {
        self.hovered = menu_step(&self.items(), self.hovered, down);
    }

    /// What line `index` does: opens the file with its app, or makes its
    /// app the default. `Change default…` turns the submenu into the pick
    /// instead, its current default lit, and chooses nothing.
    pub fn choose(&mut self, index: usize) -> Option<Choice> {
        if self.picking {
            let (app, _) = self.apps.get(index.checked_sub(1)?)?;
            return Some(Choice::SetDefault(app.id.clone()));
        }
        if let Some((app, _)) = self.apps.get(index) {
            return Some(Choice::Open(app.id.clone()));
        }
        if self.apps.len() >= 2 && index == self.apps.len() + 1 {
            self.picking = true;
            self.scroll = 0;
            self.hovered = self.items().first().copied();
        }
        None
    }

    /// Its lines, each item's action `action` of its index: the apps, the
    /// default marked, then `Change default…` under a hairline when there
    /// is a choice; or, picking, a caption and the apps, the default
    /// checked.
    pub fn entries<A>(&self, action: impl Fn(usize) -> A) -> Vec<MenuEntry<'_, A>> {
        let mut entries = Vec::new();
        if self.picking {
            entries.push(MenuEntry::Caption(self.caption.as_str()));
            for (index, (app, icon)) in self.apps.iter().enumerate() {
                let checked = Some(index == 0);
                entries.push(item(
                    &app.name,
                    None,
                    checked,
                    Some(icon),
                    action(index + 1),
                ));
            }
        } else {
            for (index, (app, icon)) in self.apps.iter().enumerate() {
                let default = (index == 0).then_some(DEFAULT);
                entries.push(item(&app.name, default, None, Some(icon), action(index)));
            }
            if self.apps.len() >= 2 {
                entries.push(MenuEntry::Divider);
                entries.push(item(
                    CHANGE_DEFAULT,
                    None,
                    None,
                    None,
                    action(self.apps.len() + 1),
                ));
            }
        }
        entries
    }

    /// Each of its lines' heights.
    #[must_use]
    pub fn heights(&self) -> Vec<i32> {
        menu_heights(&self.entries(|index| index))
    }

    /// Its items, by line.
    fn items(&self) -> Vec<usize> {
        self.entries(|index| index)
            .iter()
            .filter_map(|entry| match entry {
                MenuEntry::Item(item) => Some(item.action),
                MenuEntry::Caption(_) | MenuEntry::Divider => None,
            })
            .collect()
    }
}

/// An item of the submenu, an app's with its icon.
const fn item<'a, A>(
    label: &'a str,
    shortcut: Option<&'a str>,
    checked: Option<bool>,
    icon: Option<&'a AppIcon>,
    action: A,
) -> MenuEntry<'a, A> {
    MenuEntry::Item(MenuItem {
        label,
        shortcut,
        checked,
        danger: false,
        submenu: false,
        icon,
        action,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apps(names: &[&str]) -> Vec<(FileHandler, AppIcon)> {
        names
            .iter()
            .map(|name| {
                let handler = FileHandler {
                    id: name.to_lowercase(),
                    name: (*name).to_owned(),
                };
                (handler, AppIcon::TextEditor)
            })
            .collect()
    }

    /// Each line as text: an item's label, its mark and its check.
    fn lines(open_with: &OpenWith) -> Vec<String> {
        open_with
            .entries(|index| index)
            .iter()
            .map(|entry| match entry {
                MenuEntry::Item(item) => {
                    let mut line = item.label.to_owned();
                    if let Some(shortcut) = item.shortcut {
                        line = format!("{line} [{shortcut}]");
                    }
                    if let Some(checked) = item.checked {
                        line = format!("{line} ({checked})");
                    }
                    line
                }
                MenuEntry::Caption(text) => format!("# {text}"),
                MenuEntry::Divider => "---".to_owned(),
            })
            .collect()
    }

    #[test]
    fn it_lists_the_apps_and_picks_a_new_default_in_place() {
        let path = Path::new("/home/seat/Desktop/Notes.MD");
        assert_eq!(OpenWith::new(path, Vec::new()), None, "no app, no submenu");
        let mut open_with =
            OpenWith::new(path, apps(&["Editor", "Viewer", "Chromium"])).expect("a submenu");
        assert!(!open_with.is_open());
        assert_eq!(
            lines(&open_with),
            [
                "Editor [Default]",
                "Viewer",
                "Chromium",
                "---",
                "Change default…"
            ]
        );
        let icons: Vec<bool> = open_with
            .entries(|index| index)
            .iter()
            .map(|entry| matches!(entry, MenuEntry::Item(MenuItem { icon: Some(_), .. })))
            .collect();
        assert_eq!(
            icons,
            [true, true, true, false, false],
            "each app with its icon"
        );
        assert_eq!(open_with.heights().len(), 5);
        assert_eq!(open_with.choose(1), Some(Choice::Open("viewer".to_owned())));
        assert_eq!(open_with.choose(3), None, "a divider does nothing");

        open_with.open(true);
        assert_eq!(
            open_with.hovered(),
            Some(0),
            "the keyboard starts at the top"
        );
        open_with.step(false);
        assert_eq!(open_with.hovered(), Some(0), "and stops there");
        for _ in 0..4 {
            open_with.step(true);
        }
        assert_eq!(open_with.hovered(), Some(4), "past the divider, to the end");
        assert!(!open_with.hover(3), "a divider never lights");

        assert_eq!(open_with.choose(4), None, "Change default… picks instead");
        assert!(open_with.is_picking() && open_with.is_focused());
        assert_eq!(
            lines(&open_with),
            [
                "# Default for .md",
                "Editor (true)",
                "Viewer (false)",
                "Chromium (false)"
            ]
        );
        assert_eq!(open_with.hovered(), Some(1), "the current default lit");
        assert_eq!(open_with.choose(0), None, "the caption does nothing");
        assert_eq!(
            open_with.choose(2),
            Some(Choice::SetDefault("viewer".to_owned()))
        );
        // Shutting it gives the pick up.
        open_with.close();
        assert!(!open_with.is_open() && !open_with.is_picking());
        open_with.open(false);
        assert_eq!(open_with.hovered(), None, "the pointer is on its item");
        assert_eq!(lines(&open_with)[0], "Editor [Default]");
    }

    #[test]
    fn one_app_alone_offers_no_other_default() {
        let mut open_with =
            OpenWith::new(Path::new("README"), apps(&["Chromium"])).expect("a submenu");
        assert_eq!(lines(&open_with), ["Chromium [Default]"]);
        assert_eq!(open_with.choose(2), None);
        assert!(!open_with.is_picking());
        open_with.picking = true;
        assert_eq!(
            lines(&open_with)[0],
            "# Default app",
            "a file without an extension"
        );
    }

    #[test]
    fn a_tall_submenu_scrolls_to_reach_change_default() {
        let names = [
            "App1", "App2", "App3", "App4", "App5", "App6", "App7", "App8", "App9", "App10",
        ];
        let mut open_with = OpenWith::new(Path::new("notes.md"), apps(&names)).expect("a submenu");
        let card_height = 140;
        open_with.open(true);
        assert_eq!(open_with.scroll_offset(), 0);
        // Stepping down to the final item (`Change default…`) scrolls it into view.
        for _ in 0..names.len() {
            open_with.step(true);
            open_with.keep_hovered_in_view(card_height);
        }
        let change_default = names.len() + 1;
        assert_eq!(open_with.hovered(), Some(change_default));
        assert!(open_with.scroll_offset() > 0, "scrolled down to bottom");
        // Wheel scrolling clamps cleanly to both ends.
        assert!(open_with.scroll(-10_000, card_height));
        assert_eq!(open_with.scroll_offset(), 0);
        assert!(open_with.scroll(10_000, card_height));
        assert!(open_with.scroll_offset() > 0);
        // Moving back onto the parent item (`open(false)`) and then focusing
        // the submenu with the keyboard (`open(true)`) brings item 0 back into view.
        open_with.open(false);
        assert!(open_with.scroll_offset() > 0);
        open_with.open(true);
        assert_eq!(open_with.hovered(), Some(0));
        assert_eq!(open_with.scroll_offset(), 0);
        // Entering default-picker mode resets scroll to the top.
        assert!(open_with.scroll(10_000, card_height));
        assert_eq!(open_with.choose(change_default), None);
        assert!(open_with.is_picking());
        assert_eq!(open_with.scroll_offset(), 0);
    }

    #[test]
    fn a_pointer_heading_for_the_submenu_keeps_it_until_it_pauses() {
        let start = Instant::now();
        // A submenu to the right of a menu whose `Open with` row is at
        // y 40.
        let submenu = Rect::new_clamped(200, 30, 160, 200);
        let mut aim = SubmenuAim::default();
        assert!(!aim.heads_for((150, 40), submenu, start), "no move yet");
        let step = Duration::from_millis(16);
        // Down and to the right, toward its lower items.
        assert!(aim.heads_for((160, 60), submenu, start + step));
        assert!(aim.is_holding());
        assert_eq!(aim.take_expired(start + step * 2), None);
        assert!(aim.heads_for((175, 90), submenu, start + step * 2));
        // Pausing without another move expires the held point after AIM_GRACE.
        assert_eq!(
            aim.take_expired(start + step * 2 + AIM_GRACE),
            Some((175, 90))
        );
        assert!(!aim.is_holding());
        aim.start((175, 90), start + step * 2);
        // Straight down, away from it.
        assert!(!aim.heads_for((175, 140), submenu, start + step * 3));
        // Toward it again, but after a pause.
        let late = start + step * 3 + AIM_GRACE + step;
        assert!(!aim.heads_for((185, 145), submenu, late));
        // A submenu to the left is aimed at through its right edge.
        let left = Rect::new_clamped(0, 30, 100, 200);
        aim.reset();
        assert!(!aim.heads_for((150, 40), left, start));
        assert!(aim.heads_for((130, 70), left, start + step));
        assert!(!aim.heads_for((160, 70), left, start + step * 2));
    }
}
