//! The taskbar's pinned apps, its context menus and `Show desktop`. A Start
//! menu app or a desktop shortcut dropped on the taskbar, or an app pinned
//! from its menu, shows as an icon before the window buttons while none of
//! its windows is open, whose button stands for it then; dragging a pinned
//! icon along the bar moves it. A right press on a window button, a pinned
//! app, the audio button or the bar opens its menu, one of the shell's
//! context menus ([`super::desktop`]), just off the bar; the Start menu's
//! apps have theirs too.

use std::time::Instant;

use hotseat_proto::TaskbarPosition;

use super::desktop::{Choices, MenuCommand, MenuLine, MenuTarget, Submenu};
use super::{BAR, Drag, Hit, Hover, Placement, ShellAction, Window, WindowId, WindowManager};
use crate::apps::AppEntry;
use crate::damage::Rect;
use crate::shell::desktop::MAX_PINNED_APPS;

/// The accent bar marking where a Start menu app carried over the taskbar
/// would be pinned, in the gap there: its width and height.
const PIN_MARK: (i32, i32) = (2, 24);

/// The windows `Show desktop` minimized, bottom to top, and the one that
/// had the focus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ShownDesktop {
    windows: Vec<WindowId>,
    focused: Option<WindowId>,
}

impl WindowManager {
    // ---- Pinned apps -------------------------------------------------------

    /// The apps pinned to the taskbar, by their desktop file ids, in its
    /// order.
    #[must_use]
    pub fn pinned_apps(&self) -> &[String] {
        &self.pinned_apps
    }

    /// The Start menu app pinned `index`th, while there is one by its id.
    #[must_use]
    pub fn pinned_app(&self, index: usize) -> Option<&AppEntry> {
        let id = self.pinned_apps.get(index)?;
        self.apps.iter().find(|app| app.id == *id)
    }

    /// The pinned apps the taskbar shows an icon for, by their places among
    /// the pinned apps: the Start menu apps none of whose windows is open,
    /// as a window's button stands for its app.
    pub(super) fn pinned_shown(&self) -> Vec<usize> {
        let running: Vec<&str> = self
            .windows
            .iter()
            .filter_map(|window| self.window_app(window))
            .map(|app| app.id.as_str())
            .collect();
        (0..self.pinned_apps.len())
            .filter(|&index| {
                self.pinned_app(index)
                    .is_some_and(|app| !running.contains(&app.id.as_str()))
            })
            .collect()
    }

    /// Pins `app` `at` its place among the pinned apps, saying so in a
    /// toast from `now`, or moves it there when pinned already. Changes
    /// nothing when it is there already, or when [`MAX_PINNED_APPS`] are
    /// pinned.
    pub(super) fn pin_app(&mut self, app: &AppEntry, at: usize, now: Instant) {
        let mut at = at.min(self.pinned_apps.len());
        let pinned = self.pinned_apps.iter().position(|other| *other == app.id);
        match pinned {
            Some(pinned) => {
                if pinned < at {
                    at -= 1;
                }
                if pinned == at {
                    return;
                }
                self.pinned_apps.remove(pinned);
            }
            None if self.pinned_apps.len() >= MAX_PINNED_APPS => return,
            None => self.show_toast(format!("Pinned {}", app.name), now),
        }
        self.pinned_apps.insert(at, app.id.clone());
        self.pins_changed();
    }

    /// Unpins the app `id`.
    pub(super) fn unpin_app(&mut self, id: &str) {
        let before = self.pinned_apps.len();
        self.pinned_apps.retain(|other| other != id);
        if self.pinned_apps.len() != before {
            self.pins_changed();
        }
    }

    /// The pinned apps changed: they are kept for the next boot, and the
    /// taskbar's buttons move.
    fn pins_changed(&mut self) {
        self.pins_changed = true;
        self.taskbar_moved();
    }

    /// Shows the apps `pinned` on the taskbar, as kept since the last boot.
    pub(super) fn set_pinned_apps(&mut self, pinned: Vec<String>) {
        self.pinned_apps = pinned;
        self.pins_changed = false;
        self.taskbar_moved();
    }

    /// The pinned apps to keep for the next boot, once they changed since
    /// they were last taken.
    pub(super) fn take_pinned_apps(&mut self) -> Option<Vec<String>> {
        std::mem::take(&mut self.pins_changed).then(|| self.pinned_apps.clone())
    }

    /// The taskbar's buttons moved: none stays lit where it was, and the
    /// bar is redrawn.
    pub(super) fn taskbar_moved(&mut self) {
        if matches!(self.hover, Some(Hover::Pill(_) | Hover::Pinned(_))) {
            self.clear_hover();
        }
        self.damage_taskbar();
    }

    /// Where the Start menu app carried to `x`, `y` would be pinned, over
    /// the taskbar between the launcher and the tray: before the first
    /// pinned app's icon whose middle is past `x`, or after them all; and
    /// the mark showing it, in the gap there. `None` elsewhere, or when no
    /// more apps can be pinned.
    pub(super) fn pin_drop_at(&self, x: i32, y: i32) -> Option<(usize, Rect)> {
        let app = self.pinnable_app()?;
        let layout = self.taskbar_layout()?;
        let full = self.pinned_apps.len() >= MAX_PINNED_APPS && !self.pinned_apps.contains(&app.id);
        let tray = layout
            .mode
            .or(layout.audio)
            .or(layout.clock)
            .map_or(layout.bar.right(), Rect::x);
        if full || !layout.bar.contains(x, y) || x < layout.launcher.right() || x >= tray {
            return None;
        }
        let slot = layout
            .pinned
            .iter()
            .take_while(|(_, icon)| icon.x() + icon.width() / 2 < x)
            .count();
        let at = layout
            .pinned
            .get(slot)
            .map_or(self.pinned_apps.len(), |&(index, _)| index);
        let center = match slot
            .checked_sub(1)
            .and_then(|before| layout.pinned.get(before))
        {
            Some((_, before)) => before.right() + BAR.gap / 2,
            None => layout.launcher.right() + BAR.edge / 2,
        };
        let mark = Rect::new_clamped(
            center - PIN_MARK.0 / 2,
            layout.launcher.y() + (BAR.item - PIN_MARK.1) / 2,
            PIN_MARK.0,
            PIN_MARK.1,
        );
        Some((at, mark))
    }

    /// Marks where a Start menu app carried over the taskbar would be
    /// pinned, `drop`, redrawing the mark where it was and is.
    pub(super) fn set_pin_drop(&mut self, drop: Option<(usize, Rect)>) {
        if self.pin_drop == drop {
            return;
        }
        for (_, mark) in [self.pin_drop, drop].into_iter().flatten() {
            self.damage.add(mark);
        }
        self.pin_drop = drop;
    }

    /// The mark showing where a Start menu app carried over the taskbar
    /// would be pinned.
    #[must_use]
    pub fn taskbar_pin_mark(&self) -> Option<Rect> {
        self.pin_drop.map(|(_, mark)| mark)
    }

    /// Whether the `index`th pinned app's icon is carried along the
    /// taskbar: it draws faded where it was.
    #[must_use]
    pub fn pinned_dragged(&self, index: usize) -> bool {
        matches!(
            self.drag,
            Some(Drag::PinnedApp { index: dragged, dragging: true, .. }) if dragged == index
        )
    }

    // ---- Menus -------------------------------------------------------------

    /// A secondary press on the taskbar's `hit`, at `x` along it: the menu
    /// of a window's button, of a pinned app or of the bar itself, over the
    /// bar at the screen's foot and under it at the top.
    pub(super) fn open_taskbar_menu(&mut self, hit: Hit, x: i32) {
        let (groups, target, submenu) = match hit {
            Hit::Pill(id) => {
                let Some(groups) = self.window_menu(id) else {
                    return;
                };
                (groups, MenuTarget::Window(id), None)
            }
            Hit::Pinned(index) => {
                let Some(id) = self.pinned_apps.get(index).cloned() else {
                    return;
                };
                let groups = vec![vec![
                    MenuLine::Item(MenuCommand::OpenApp),
                    MenuLine::Item(MenuCommand::UnpinFromTaskbar),
                ]];
                (groups, MenuTarget::Pinned(id), None)
            }
            Hit::Audio => {
                let command = if self.is_silent() {
                    MenuCommand::Unmute
                } else {
                    MenuCommand::Mute
                };
                (vec![vec![MenuLine::Item(command)]], MenuTarget::Audio, None)
            }
            Hit::Taskbar => {
                let groups = vec![
                    vec![
                        MenuLine::Item(MenuCommand::TaskbarPosition),
                        MenuLine::Item(MenuCommand::ShowDesktop),
                    ],
                    vec![MenuLine::Item(MenuCommand::Settings)],
                ];
                let position = Submenu::TaskbarPosition(Choices::default(), self.style.taskbar);
                (groups, MenuTarget::Taskbar, Some(position))
            }
            _ => return,
        };
        // Opened at the work area's edge by the bar, the menu flips to end
        // there at the foot, and is kept inside it.
        let work = self.work_area();
        let y = if self.style.taskbar == TaskbarPosition::Top {
            work.y()
        } else {
            work.bottom()
        };
        self.open_context_menu((x, y), groups, target, submenu, false);
    }

    /// The lines of the menu of window `id`'s taskbar button: minimize or
    /// restore it, maximize or unmaximize it, pin or unpin its app when it
    /// has a Start menu app, and close it.
    fn window_menu(&self, id: WindowId) -> Option<Vec<Vec<MenuLine>>> {
        let window = self.window(id)?;
        let shown = if window.is_minimized() {
            MenuCommand::Restore
        } else {
            MenuCommand::Minimize
        };
        let size = if window.placement() == Placement::Maximized {
            MenuCommand::Unmaximize
        } else {
            MenuCommand::Maximize
        };
        let mut first = vec![MenuLine::Item(shown), MenuLine::Item(size)];
        if let Some(app) = self.window_app(window) {
            if self.pinned_apps.contains(&app.id) {
                first.push(MenuLine::Item(MenuCommand::UnpinFromTaskbar));
            } else if self.pinned_apps.len() < MAX_PINNED_APPS {
                first.push(MenuLine::Item(MenuCommand::PinToTaskbar));
            }
        }
        Some(vec![first, vec![MenuLine::Item(MenuCommand::Close)]])
    }

    /// Does the taskbar menu's `command` on what it was opened on,
    /// `target`, once the menu closed at `now`.
    pub(super) fn run_taskbar_command(
        &mut self,
        command: MenuCommand,
        target: MenuTarget,
        now: Instant,
    ) -> Option<ShellAction> {
        match (command, target) {
            (MenuCommand::Minimize, MenuTarget::Window(id)) => self.minimize_window(id),
            (MenuCommand::Restore, MenuTarget::Window(id)) => self.raise(id),
            (MenuCommand::Maximize, MenuTarget::Window(id)) => {
                self.place(id, Placement::Maximized);
                self.raise(id);
            }
            (MenuCommand::Unmaximize, MenuTarget::Window(id)) => {
                self.place(id, Placement::Normal);
                self.raise(id);
            }
            (MenuCommand::PinToTaskbar, MenuTarget::Window(id)) => {
                let app = self.window_app(self.window(id)?)?.clone();
                self.pin_app(&app, self.pinned_apps.len(), now);
            }
            (MenuCommand::UnpinFromTaskbar, MenuTarget::Window(id)) => {
                let app = self.window_app(self.window(id)?)?.id.clone();
                self.unpin_app(&app);
            }
            (MenuCommand::Close, MenuTarget::Window(id)) => return Some(ShellAction::Close(id)),
            (MenuCommand::OpenApp, MenuTarget::Pinned(id)) => {
                let app = self.apps.iter().find(|app| app.id == id)?;
                return Some(ShellAction::LaunchApp(app.clone()));
            }
            (MenuCommand::UnpinFromTaskbar, MenuTarget::Pinned(id)) => self.unpin_app(&id),
            (MenuCommand::Open, MenuTarget::App(app)) => {
                self.close_launcher_menu();
                return Some(ShellAction::LaunchApp(app));
            }
            (MenuCommand::PinToTaskbar, MenuTarget::App(app)) => {
                self.pin_app(&app, self.pinned_apps.len(), now);
            }
            (MenuCommand::UnpinFromTaskbar, MenuTarget::App(app)) => self.unpin_app(&app.id),
            (MenuCommand::AddToDesktop, MenuTarget::App(app)) => {
                return Some(ShellAction::AddToDesktop { app, at: None });
            }
            (MenuCommand::Mute | MenuCommand::Unmute, MenuTarget::Audio) => {
                return self.toggle_mute();
            }
            (MenuCommand::ShowDesktop, _) => self.toggle_show_desktop(),
            (MenuCommand::Settings, _) => return Some(ShellAction::OpenSettings),
            _ => {}
        }
        None
    }

    // ---- Show desktop ------------------------------------------------------

    /// `Logo+D`, and the taskbar's `Show desktop`: while any window shows,
    /// minimizes every one, remembering which; else shows those of them
    /// still there and minimized again, as they were stacked, the one that
    /// had the focus on top. Restoring, opening or focusing another window
    /// forgets them.
    pub(super) fn toggle_show_desktop(&mut self) {
        // Quick Look, which can't be minimized, closes.
        self.dismiss_panel();
        let shown: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|window| !window.is_minimized() && !window.is_panel())
            .map(Window::id)
            .collect();
        if shown.is_empty() {
            let Some(hidden) = self.shown_desktop.take() else {
                return;
            };
            let back: Vec<WindowId> = hidden
                .windows
                .into_iter()
                .filter(|&id| self.window(id).is_some_and(Window::is_minimized))
                .collect();
            let focused = hidden.focused.filter(|id| back.contains(id));
            for &id in back.iter().chain(&focused) {
                self.raise(id);
            }
            return;
        }
        let focused = self.focused();
        for &id in &shown {
            self.minimize(id);
        }
        self.shown_desktop = Some(ShownDesktop {
            windows: shown,
            focused,
        });
    }
}
