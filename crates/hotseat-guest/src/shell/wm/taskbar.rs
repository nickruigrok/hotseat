//! The taskbar's app buttons, its context menus and `Show desktop`.
//!
//! Each app has one button, of one size, its windows stacked under it: a
//! pinned app's stays anchored in its place, running or not, and the
//! running apps not pinned follow, in the order they opened. A Start menu
//! app or a desktop shortcut dropped on the taskbar, or an app pinned from
//! its menu, is pinned; dragging a pinned button along the bar moves it,
//! and dragging another trades places with its neighbors. A mark under a
//! button shows its app runs, wide in the accent for the focused app's;
//! more than one window shows a second plate behind the button. Buttons
//! light and press with short eases, slide over as apps open and close,
//! and a pinned app's hops once as it starts; settled, nothing runs.
//!
//! A right press on an app's button or the bar opens its menu, one of the shell's context menus ([`super::desktop`]), just off
//! the bar; the Start menu's apps have theirs too.

use std::time::{Duration, Instant};

use hotseat_proto::TaskbarPosition;

use super::desktop::{Choices, MenuCommand, MenuLine, MenuTarget, Submenu};
use super::task_preview::PreviewBefore;
use super::{
    ACTIVE_MARK, BAR, CLOCK_WIDTH, Drag, Hit, Hover, PILL_GLIDE, PILL_SETTLE, Placement,
    RESTING_MARK, SHOW_DESKTOP_GAP, SHOW_DESKTOP_WIDTH, ShellAction, TASK_BUTTON, TASK_REFLOW,
    Task, TaskGlide, TaskbarLayout, ToastKind, Window, WindowId, WindowManager, dragged_pill,
    item_y,
};
use crate::apps::AppEntry;
use crate::damage::Rect;
use crate::shell::desktop::MAX_PINNED_APPS;
use crate::shell::{to_f32, to_i32};
use crate::ui::motion::{FAST, Tween};

/// The accent bar marking where a Start menu app carried over the taskbar
/// would be pinned, in the gap there: its width and height.
const PIN_MARK: (i32, i32) = (2, 24);

/// How long a pinned app's button hops as the app starts, and how high.
const LAUNCH_HOP: Duration = Duration::from_millis(360);
const HOP_HEIGHT: f32 = 4.0;
/// How far a pressed button's icon shrinks.
const PRESS_SCALE: f32 = 0.86;

/// The windows `Show desktop` minimized, bottom to top, and the one that
/// had the focus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ShownDesktop {
    windows: Vec<WindowId>,
    focused: Option<WindowId>,
}

/// What groups a window on the taskbar: its pinned app, else its Start
/// menu app or app id, ignoring case; a window without an app id stands
/// alone.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GroupKey {
    Pinned(usize),
    App(String),
    Alone(WindowId),
}

/// The windows under each app's button, in the taskbar's order: each
/// pinned app's, by its place among the pinned apps, and the groups of
/// the apps not pinned, in the order of their first windows.
pub(in crate::shell) struct TaskWindows {
    pinned: Vec<Vec<WindowId>>,
    groups: Vec<Vec<WindowId>>,
}

impl TaskWindows {
    /// The windows under `task`'s button, in the taskbar's order: empty for
    /// a pinned app not running.
    pub(in crate::shell) fn for_task(&self, task: Task) -> &[WindowId] {
        match task {
            Task::Pinned(index) => self.pinned.get(index).map(Vec::as_slice),
            Task::Windows(id) => self
                .groups
                .iter()
                .find(|group| group.first() == Some(&id))
                .map(Vec::as_slice),
        }
        .unwrap_or(&[])
    }
}

/// Lights easing in on one key and out on the others, such as the
/// taskbar's parts under the pointer: each eases toward 1 while it is the
/// one on, else toward 0, from the tick after it changed; settled at 0 it
/// is let go, so nothing is kept or runs at rest.
#[derive(Debug)]
pub(super) struct Fades<K> {
    fades: Vec<(K, Tween)>,
}

impl<K> Default for Fades<K> {
    fn default() -> Self {
        Self { fades: Vec::new() }
    }
}

impl<K: Copy + PartialEq> Fades<K> {
    /// Heads `on`'s fade toward 1 and every other's toward 0 at `now`,
    /// letting go of those settled at 0; whether any still moves at `now`,
    /// and whether any moved at `before`, the last tick, so the frame it
    /// ends on is drawn too. Under `reduced_motion`, it snaps to the new
    /// target in one frame.
    pub(super) fn tick(
        &mut self,
        on: Option<K>,
        now: Instant,
        before: Instant,
        reduced_motion: bool,
    ) -> (bool, bool) {
        if reduced_motion {
            let mut moved = self.fades.iter().any(|(key, fade)| {
                let target = if Some(*key) == on { 1.0 } else { 0.0 };
                (fade.value(before) - target).abs() >= f32::EPSILON
            });
            if let Some(on) = on
                && !self.fades.iter().any(|(key, _)| *key == on)
            {
                moved = true;
            }
            self.fades.clear();
            if let Some(on) = on {
                self.fades.push((on, Tween::settled(1.0)));
            }
            return (false, moved);
        }
        if let Some(on) = on
            && !self.fades.iter().any(|(key, _)| *key == on)
        {
            self.fades.push((on, Tween::settled(0.0)));
        }
        let (mut moving, mut moved) = (false, false);
        for (key, fade) in &mut self.fades {
            let target = if Some(*key) == on { 1.0 } else { 0.0 };
            fade.retarget(target, now, FAST);
            moving |= fade.is_active(now);
            moved |= fade.is_active(before);
        }
        self.fades
            .retain(|(key, fade)| Some(*key) == on || fade.is_active(now));
        (moving, moved)
    }

    /// How lit `key` is at `now`, from 0 to 1, while it is `on` or not; a
    /// change no tick has seen yet shows settled.
    pub(super) fn value(&self, key: K, on: bool, now: Instant) -> f32 {
        let target = if on { 1.0 } else { 0.0 };
        self.fades
            .iter()
            .find(|(other, _)| *other == key)
            .map_or(target, |(_, fade)| fade.toward(target, now))
    }

    /// Ends every fade where it is heading.
    pub(super) fn clear(&mut self) {
        self.fades.clear();
    }
}

/// Whether `hover` is a part of the taskbar, which lights easing.
const fn is_taskbar_hover(hover: Hover) -> bool {
    matches!(
        hover,
        Hover::Launcher | Hover::Pill(_) | Hover::Pinned(_) | Hover::Clock | Hover::ShowDesktop
    )
}

impl WindowManager {
    // ---- Layout ------------------------------------------------------------

    /// The tray at the bar's end, from its right: `Show desktop`'s strip,
    /// and the Control Center button (showing the clock when enabled, or a
    /// compact sound/controls icon when the clock is hidden so audio and
    /// quick controls remain reachable).
    fn tray(&self, bar: Rect) -> (Option<Rect>, Rect) {
        let show_desktop = Rect::new_clamped(
            bar.right() - SHOW_DESKTOP_WIDTH,
            bar.y(),
            SHOW_DESKTOP_WIDTH,
            bar.height(),
        );
        let end = show_desktop.x() - SHOW_DESKTOP_GAP;
        let width = if self.style.clock {
            CLOCK_WIDTH
        } else {
            BAR.item
        };
        let clock = Some(Rect::new_clamped(
            end - width,
            item_y(bar, BAR.item),
            width,
            BAR.item,
        ));
        (clock, show_desktop)
    }

    /// The taskbar's parts, or `None` when it is hidden: the launcher at
    /// the left, then the pinned apps' buttons, anchored, then the running
    /// apps not pinned, every button the bar's gap apart, and the tray at
    /// the right. Every
    /// running app keeps its button while there is room; the pinned apps
    /// not running take what is left, in their order. Past what fits, the
    /// last running apps are left out. Hit testing and drawing both use
    /// it.
    #[must_use]
    pub fn taskbar_layout(&self) -> Option<TaskbarLayout> {
        let bar = self.taskbar_bar()?;
        let (clock, show_desktop) = self.tray(bar);
        let y = item_y(bar, BAR.item);
        let launcher = Rect::new_clamped(bar.x() + BAR.edge, y, BAR.item, BAR.item);
        let left = launcher.right() + BAR.edge;
        let right = clock.map_or(show_desktop.x(), Rect::x) - BAR.edge;
        let tasks = self.task_windows_all();
        let fits = |pinned: usize, groups: usize| {
            let count = i32::try_from(pinned + groups).unwrap_or(i32::MAX);
            count == 0
                || count
                    .saturating_mul(TASK_BUTTON + BAR.gap)
                    .saturating_sub(BAR.gap)
                    <= right - left
        };
        let installed: Vec<usize> = (0..self.pinned_apps.len())
            .filter(|&index| self.pinned_app(index).is_some())
            .collect();
        let running = |index: &usize| tasks.pinned.get(*index).is_some_and(|w| !w.is_empty());
        let mut kept: Vec<usize> = installed.iter().copied().filter(running).collect();
        let mut groups = tasks.groups.len();
        while !fits(kept.len(), groups) {
            if groups > 0 {
                groups -= 1;
            } else {
                kept.pop();
            }
        }
        for &index in &installed {
            if !running(&index) && fits(kept.len() + 1, groups) {
                kept.push(index);
            }
        }
        let pinned = installed.into_iter().filter(|index| kept.contains(index));
        let mut x = left;
        let mut place = || {
            let rect = Rect::new_clamped(x, y, TASK_BUTTON, BAR.item);
            x += TASK_BUTTON + BAR.gap;
            (rect.right() <= right).then_some(rect)
        };
        let pinned: Vec<(usize, Rect)> =
            pinned.map_while(|index| Some((index, place()?))).collect();
        let pills: Vec<(WindowId, Rect)> = tasks
            .groups
            .iter()
            .take(groups)
            .filter_map(|group| group.first().copied())
            .map_while(|id| Some((id, place()?)))
            .collect();
        Some(TaskbarLayout {
            bar,
            launcher,
            pinned,
            pills,
            clock,
            show_desktop,
        })
    }

    /// The taskbar's app buttons where they are drawn now, the one being
    /// dragged last, over the others: it follows the pointer, and the
    /// others glide into their places.
    #[must_use]
    pub fn drawn_tasks(&self, layout: &TaskbarLayout) -> Vec<(Task, Rect)> {
        let dragged = match self.drag {
            Some(Drag::Pill {
                id,
                grab_x,
                current_x,
                dragging: true,
                ..
            }) => Some((id, grab_x, current_x)),
            _ => None,
        };
        let mut tasks: Vec<(Task, Rect)> = layout
            .tasks()
            .map(|(task, slot)| match (task, dragged) {
                (Task::Windows(id), Some((dragged, grab_x, current_x))) if dragged == id => {
                    let index = layout.pills.iter().position(|&(pill, _)| pill == id);
                    let drawn =
                        index.and_then(|index| dragged_pill(layout, index, grab_x, current_x));
                    (task, drawn.unwrap_or(slot))
                }
                _ => {
                    // A glide no tick has set off yet draws it in place.
                    let offset = self
                        .task_glides
                        .iter()
                        .find(|glide| glide.task == task)
                        .map_or(0.0, |glide| glide.offset.toward(0.0, self.now));
                    (task, slot.translate(to_i32(offset.round()), 0))
                }
            })
            .collect();
        tasks.sort_by_key(|&(task, _)| {
            dragged.is_some_and(|(dragged, ..)| task == Task::Windows(dragged))
        });
        tasks
    }

    // ---- Apps' windows -----------------------------------------------------

    /// What groups `window` on the taskbar.
    fn group_key(&self, window: &Window) -> GroupKey {
        if let Some(app) = self.window_app(window) {
            return self
                .pinned_apps
                .iter()
                .position(|pinned| *pinned == app.id)
                .map_or_else(
                    || GroupKey::App(app.id.to_ascii_lowercase()),
                    GroupKey::Pinned,
                );
        }
        if window.app_id.is_empty() {
            GroupKey::Alone(window.id)
        } else {
            GroupKey::App(window.app_id.to_ascii_lowercase())
        }
    }

    /// The windows under each app's button.
    pub(in crate::shell) fn task_windows_all(&self) -> TaskWindows {
        let mut pinned = vec![Vec::new(); self.pinned_apps.len()];
        let mut groups: Vec<(GroupKey, Vec<WindowId>)> = Vec::new();
        for window in self.taskbar_order.iter().filter_map(|&id| self.window(id)) {
            let key = self.group_key(window);
            if let GroupKey::Pinned(index) = key
                && let Some(windows) = pinned.get_mut(index)
            {
                windows.push(window.id);
            } else if let Some((_, windows)) = groups.iter_mut().find(|(other, _)| *other == key) {
                windows.push(window.id);
            } else {
                groups.push((key, vec![window.id]));
            }
        }
        TaskWindows {
            pinned,
            groups: groups.into_iter().map(|(_, windows)| windows).collect(),
        }
    }

    /// The windows under `task`'s button, in the taskbar's order: none for
    /// a pinned app not running.
    #[must_use]
    pub fn task_windows(&self, task: Task) -> Vec<WindowId> {
        let mut all = self.task_windows_all();
        match task {
            Task::Pinned(index) => all.pinned.get_mut(index).map(std::mem::take),
            Task::Windows(id) => all
                .groups
                .into_iter()
                .find(|group| group.first() == Some(&id)),
        }
        .unwrap_or_default()
    }

    /// The button `id`'s window is under.
    pub(super) fn task_of(&self, id: WindowId) -> Option<Task> {
        let all = self.task_windows_all();
        let pinned = all
            .pinned
            .iter()
            .position(|windows| windows.contains(&id))
            .map(Task::Pinned);
        pinned.or_else(|| {
            all.groups
                .iter()
                .find(|group| group.contains(&id))
                .and_then(|group| group.first().copied())
                .map(Task::Windows)
        })
    }

    /// The mark under the button of `windows`, a task's
    /// ([`WindowManager::task_windows`]), now: its width, and how much of
    /// the accent it takes, from 0 to 1. The focused app's is wide in the
    /// accent, a running one's narrow, one not running's gone; when focus
    /// moves between apps, the two apps' marks glide between the two.
    #[must_use]
    pub fn task_mark(&self, windows: &[WindowId]) -> (f32, f32) {
        if windows.is_empty() {
            return (0.0, 0.0);
        }
        let focused = self.focused();
        let (before, now) = self.mark_windows;
        let glide = if now == focused {
            self.mark.value(self.now)
        } else {
            1.0
        };
        let has = |id: Option<WindowId>| id.is_some_and(|id| windows.contains(&id));
        match (has(focused), has(before) && now == focused) {
            (true, true) => (ACTIVE_MARK, 1.0),
            (true, false) => (RESTING_MARK + (ACTIVE_MARK - RESTING_MARK) * glide, glide),
            (false, true) => (
                ACTIVE_MARK + (RESTING_MARK - ACTIVE_MARK) * glide,
                1.0 - glide,
            ),
            (false, false) => (RESTING_MARK, 0.0),
        }
    }

    /// How lit the taskbar's `hover` is now, from 0 to 1, easing in as the
    /// pointer comes onto it and out as it leaves.
    #[must_use]
    pub fn taskbar_glow(&self, hover: Hover) -> f32 {
        self.task_glow
            .value(hover, self.hover == Some(hover), self.now)
    }

    /// The taskbar button held down while the pointer is on it, which
    /// looks pressed.
    fn pressed_task(&self) -> Option<Task> {
        let (x, y) = self.pointer;
        let on = |task: Task| {
            self.taskbar_layout()
                .and_then(|layout| layout.task(task))
                .is_some_and(|rect| rect.contains(x, y))
        };
        match self.drag {
            Some(Drag::Pill {
                id,
                dragging: false,
                ..
            }) => Some(Task::Windows(id)).filter(|&task| on(task)),
            Some(Drag::PinnedApp {
                index,
                dragging: false,
                ..
            }) => Some(Task::Pinned(index)).filter(|&task| on(task)),
            _ => None,
        }
    }

    /// How small `task`'s icon is drawn now, from 1 at rest down to
    /// [`PRESS_SCALE`] held, easing either way.
    #[must_use]
    pub fn task_icon_scale(&self, task: Task) -> f32 {
        let pressed = self
            .task_press
            .value(task, self.pressed_task() == Some(task), self.now);
        1.0 - (1.0 - PRESS_SCALE) * pressed
    }

    /// How far above its place `task`'s icon is drawn now: a pinned app's
    /// hops once as it starts.
    #[must_use]
    pub fn task_hop(&self, task: Task) -> f32 {
        match (task, self.bounce) {
            (Task::Pinned(index), Some((hopping, hop))) if index == hopping => {
                let along = hop.value_eased(self.now, |t| t);
                HOP_HEIGHT * (along * std::f32::consts::PI).sin()
            }
            _ => 0.0,
        }
    }

    /// Moves the taskbar's eases on to `now` from the tick `before`: the
    /// light under the pointer, the press, the hop and the buttons'
    /// glides. Whether any still moves, and whether any moved at
    /// `before`, so the frame it ends on is drawn too.
    pub(super) fn tick_taskbar(&mut self, now: Instant, before: Instant) -> (bool, bool) {
        let reduced = self.style.reduced_motion;
        let lit = self.hover.filter(|&hover| is_taskbar_hover(hover));
        let (glowing, glowed) = self.task_glow.tick(lit, now, before, reduced);
        let held = self.pressed_task();
        let (pressing, pressed) = self.task_press.tick(held, now, before, reduced);
        let (hopping, hopped) = if reduced {
            (false, self.bounce.take().is_some())
        } else {
            self.bounce.as_mut().map_or((false, false), |(_, hop)| {
                hop.retarget(1.0, now, LAUNCH_HOP);
                (hop.is_active(now), hop.is_active(before))
            })
        };
        if !hopping {
            self.bounce = None;
        }
        let glided = !self.task_glides.is_empty();
        if reduced {
            self.task_glides.clear();
        } else {
            for glide in &mut self.task_glides {
                glide.offset.retarget(0.0, now, glide.duration);
            }
            self.task_glides.retain(|glide| glide.offset.is_active(now));
        }
        let gliding = !self.task_glides.is_empty();
        (
            glowing || pressing || hopping || gliding,
            glowed || pressed || hopped || glided,
        )
    }

    /// Ends the taskbar's eases where they are heading.
    pub(super) fn finish_taskbar(&mut self) {
        self.task_glow.clear();
        self.task_press.clear();
        self.bounce = None;
        self.task_glides.clear();
    }

    /// How far from its place a taskbar button is drawn now.
    pub(super) fn task_offset(&self, task: Task) -> f32 {
        self.task_glides
            .iter()
            .find(|glide| glide.task == task)
            .map_or(0.0, |glide| glide.offset.value(self.now))
    }

    /// Glides a taskbar button `offset` pixels from its place into it,
    /// over `duration` from the next tick.
    pub(super) fn glide_task(&mut self, task: Task, offset: f32, duration: Duration) {
        self.task_glides.retain(|glide| glide.task != task);
        if !self.style.reduced_motion && offset.abs() >= 0.5 {
            self.task_glides.push(TaskGlide {
                task,
                offset: Tween::settled(offset),
                duration,
            });
        }
    }

    /// The taskbar's buttons may have moved from where they were laid out
    /// `before`, as an app opened or closed: the open preview, as it was
    /// `previewed`, follows its windows while their button stays put, each
    /// button still shown slides from where it was drawn into its new
    /// place, none stays lit where it was, and the bar is redrawn.
    pub(super) fn reflow_taskbar(
        &mut self,
        before: Option<TaskbarLayout>,
        previewed: Option<PreviewBefore>,
    ) {
        self.follow_task_preview(previewed, before.as_ref());
        let after = self.taskbar_layout();
        if before == after {
            return;
        }
        if let (Some(before), Some(after)) = (before, &after) {
            for (task, now) in after.tasks() {
                if let Some(was) = before.task(task)
                    && was.x() != now.x()
                {
                    let drawn = to_f32(was.x()) + self.task_offset(task);
                    self.glide_task(task, drawn - to_f32(now.x()), TASK_REFLOW);
                }
            }
        }
        self.taskbar_moved();
    }

    // ---- Clicks ------------------------------------------------------------

    /// A click on `task`'s button: with no window open, its pinned app
    /// starts, its button hopping; with one, it is focused, or minimized
    /// when focused already; with more, the next of them is focused, or
    /// the most recent one while none of them has the focus.
    pub(super) fn click_task(&mut self, task: Task) -> Option<ShellAction> {
        self.close_task_preview();
        let windows = self.task_windows(task);
        match (task, windows.as_slice()) {
            (Task::Pinned(index), []) => {
                let app = self.pinned_app(index)?.clone();
                if !self.style.reduced_motion {
                    self.bounce = Some((index, Tween::settled(0.0)));
                }
                self.damage_taskbar();
                Some(ShellAction::LaunchApp(app))
            }
            (_, []) => None,
            (_, &[id]) => {
                let minimized = self.window(id).is_some_and(|window| window.minimized);
                if !minimized && self.focused() == Some(id) {
                    self.minimize(id);
                } else {
                    self.raise(id);
                }
                None
            }
            (_, windows) => {
                let focused = self
                    .focused()
                    .and_then(|id| windows.iter().position(|&other| other == id));
                let next = match focused {
                    Some(at) => windows.get((at + 1) % windows.len()).copied(),
                    None => self
                        .windows
                        .iter()
                        .rev()
                        .map(Window::id)
                        .find(|id| windows.contains(id)),
                };
                if let Some(next) = next {
                    self.raise(next);
                }
                None
            }
        }
    }

    /// Trades the places of the app buttons of `id`'s windows and
    /// `other`'s, both apps not pinned, each by its first window, moving
    /// all their windows in the taskbar's order; whether they traded.
    pub(super) fn swap_tasks(&mut self, id: WindowId, other: WindowId) -> bool {
        let mut groups = self.task_windows_all().groups;
        let (Some(a), Some(b)) = (
            groups.iter().position(|group| group.first() == Some(&id)),
            groups
                .iter()
                .position(|group| group.first() == Some(&other)),
        ) else {
            return false;
        };
        if a == b {
            return false;
        }
        groups.swap(a, b);
        let mut grouped = groups.into_iter().flatten();
        // The pinned apps' windows keep their places; the others take the
        // groups' new order.
        let all = self.task_windows_all();
        let pinned: Vec<WindowId> = all.pinned.into_iter().flatten().collect();
        for slot in &mut self.taskbar_order {
            if !pinned.contains(slot)
                && let Some(next) = grouped.next()
            {
                *slot = next;
            }
        }
        true
    }

    /// Glides `task` from where it was drawn at `was` to its place now,
    /// after a dragged button passed it.
    pub(super) fn glide_passed(&mut self, task: Task, was: Rect) {
        if let Some(now) = self.taskbar_layout().and_then(|layout| layout.task(task)) {
            let drawn = to_f32(was.x()) + self.task_offset(task);
            self.glide_task(task, drawn - to_f32(now.x()), PILL_GLIDE);
        }
    }

    /// A dragged taskbar button let go glides from where it was dragged
    /// into its place.
    pub(super) fn settle_pill(&mut self, id: WindowId, grab_x: i32, current_x: i32) {
        let Some(layout) = self.taskbar_layout() else {
            return;
        };
        if let Some(index) = layout.pills.iter().position(|&(pill, _)| pill == id)
            && let Some(dragged) = dragged_pill(&layout, index, grab_x, current_x)
            && let Some((_, slot)) = layout.pills.get(index)
        {
            self.glide_task(
                Task::Windows(id),
                to_f32(dragged.x() - slot.x()),
                PILL_SETTLE,
            );
        }
        self.damage_taskbar();
    }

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
            None => self.show_toast(ToastKind::Done, format!("Pinned {}", app.name), now),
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
    /// taskbar's buttons move, the hop of one that took another's place
    /// and a preview of one by its old place with them.
    fn pins_changed(&mut self) {
        self.pins_changed = true;
        self.bounce = None;
        self.close_task_preview();
        self.taskbar_moved();
    }

    /// Shows the apps `pinned` on the taskbar, as kept since the last boot.
    pub(super) fn set_pinned_apps(&mut self, pinned: Vec<String>) {
        self.pinned_apps = pinned;
        self.pins_changed = false;
        self.bounce = None;
        self.close_task_preview();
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
        let tray = layout.tray_left();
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
    /// of an app's button, its first window's while it runs, a pinned
    /// app's while it doesn't, or of the bar itself, over the bar at the
    /// screen's foot and under it at the top.
    pub(super) fn open_taskbar_menu(&mut self, hit: Hit, x: i32) {
        let running = match hit {
            Hit::Pinned(index) => self.task_windows(Task::Pinned(index)).first().copied(),
            _ => None,
        };
        let hit = running.map_or(hit, Hit::Pill);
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
            Hit::Taskbar => {
                let mut main = Vec::new();
                let submenu = if self.locked.taskbar {
                    None
                } else {
                    main.push(MenuLine::Item(MenuCommand::TaskbarPosition));
                    Some(Submenu::TaskbarPosition(
                        Choices::default(),
                        self.style.taskbar,
                    ))
                };
                main.push(MenuLine::Item(MenuCommand::ShowDesktop));
                let groups = vec![main, vec![MenuLine::Item(MenuCommand::Settings)]];
                (groups, MenuTarget::Taskbar, submenu)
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
                return Some(ShellAction::LaunchApp(*app));
            }
            (MenuCommand::PinToTaskbar, MenuTarget::App(app)) => {
                self.pin_app(&app, self.pinned_apps.len(), now);
            }
            (MenuCommand::UnpinFromTaskbar, MenuTarget::App(app)) => self.unpin_app(&app.id),
            (MenuCommand::AddToDesktop, MenuTarget::App(app)) => {
                return Some(ShellAction::AddToDesktop {
                    app: *app,
                    at: None,
                });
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
