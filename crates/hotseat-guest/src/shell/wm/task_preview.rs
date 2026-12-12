//! The preview of a taskbar button's windows: resting the pointer on the
//! button of an app with windows open shows, a moment later, a card off
//! the bar with a live thumbnail of each, its icon and title over it and a
//! close button on the one under the pointer. Sliding on to another
//! button with windows shows its windows at once. The pointer may cross
//! from the button onto the card, which stays; a click on a thumbnail
//! shows its window, one on its close button closes it, and moving away
//! or pressing elsewhere puts the card away. It rises and fades as the
//! shell's other popovers do; settled, nothing runs.

use std::ops::ControlFlow;
use std::time::{Duration, Instant};

use hotseat_proto::MouseButton;

use super::popover::{POPOVER_SHADOW, rise_area};
use super::{Hit, Hover, ShellAction, Task, TaskbarLayout, WindowId, WindowManager};
use crate::damage::Rect;
use crate::ui::widgets::MENU_MARGIN;

/// A thumbnail's largest size, its header with the icon and title
/// included, and the smallest width it shrinks to so more fit.
const TILE: (i32, i32) = (216, 152);
const MIN_TILE_WIDTH: i32 = 120;
/// Smallest tile height that keeps its header, title and close button whole.
const MIN_TILE_HEIGHT: i32 = 40;
/// The card's padding and the gap between its thumbnails.
const PADDING: i32 = 8;
const GAP: i32 = 8;
/// A thumbnail's close button, and its inset from the thumbnail's
/// top-right corner.
pub const PREVIEW_CLOSE: i32 = 22;
const CLOSE_INSET: i32 = 5;
/// How long the pointer rests on a button before its preview shows.
pub(super) const PREVIEW_DELAY: Duration = Duration::from_millis(180);

/// The open preview: whose windows it shows, and the thumbnail under the
/// pointer, with whether its close button is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPreview {
    task: Task,
    hovered: Option<(WindowId, bool)>,
}

impl TaskPreview {
    /// The button whose windows it shows.
    #[must_use]
    pub const fn task(&self) -> Task {
        self.task
    }

    /// The thumbnail under the pointer, and whether its close button is.
    #[must_use]
    pub const fn hovered(&self) -> Option<(WindowId, bool)> {
        self.hovered
    }
}

/// The open preview before a change: whose windows it showed, which, and
/// where its card was.
#[derive(Debug)]
pub(super) struct PreviewBefore {
    task: Task,
    windows: Vec<WindowId>,
    card: Rect,
}

/// The preview's parts on the screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPreviewLayout {
    /// The whole card.
    pub card: Rect,
    /// Each window's thumbnail, in the taskbar's order.
    pub tiles: Vec<(WindowId, Rect)>,
    /// Where the pointer keeps it open: the card, and the gap between it
    /// and the bar.
    zone: Rect,
}

impl TaskPreviewLayout {
    /// The close button of the thumbnail at `tile`.
    #[must_use]
    pub fn close(tile: Rect) -> Rect {
        Rect::new_clamped(
            tile.right() - CLOSE_INSET - PREVIEW_CLOSE,
            tile.y() + CLOSE_INSET,
            PREVIEW_CLOSE,
            PREVIEW_CLOSE,
        )
    }

    /// The thumbnail at `x`, `y`, and whether its close button is there.
    #[must_use]
    pub fn part_at(&self, x: i32, y: i32) -> Option<(WindowId, bool)> {
        self.tiles
            .iter()
            .find(|(_, tile)| tile.contains(x, y))
            .map(|&(id, tile)| (id, Self::close(tile).contains(x, y)))
    }

    /// Where it draws, its shadow and the room it rises through included.
    #[must_use]
    pub fn area(&self, from_above: bool) -> Rect {
        rise_area(self.card, POPOVER_SHADOW, from_above)
    }
}

impl WindowManager {
    /// The open preview of a taskbar button's windows.
    #[must_use]
    pub const fn task_preview(&self) -> Option<&TaskPreview> {
        self.task_preview.get()
    }

    /// The open preview's parts.
    #[must_use]
    pub fn task_preview_layout(&self) -> Option<TaskPreviewLayout> {
        self.preview_card(self.task_preview.get()?.task)
    }

    /// The preview to draw, open or fading out, its parts and how far it
    /// has risen into place.
    #[must_use]
    pub fn drawn_task_preview(&self) -> Option<(&TaskPreview, TaskPreviewLayout, f32)> {
        let preview = self.task_preview.drawn()?;
        let rise = self.task_preview.rise(self.now);
        (rise > 0.0).then_some(())?;
        Some((preview, self.preview_card(preview.task)?, rise))
    }

    /// The preview of `task`'s windows: a card centered over its button,
    /// or under it below a taskbar at the top, kept on the screen, with as
    /// many thumbnails side by side as fit, each as large as the screen
    /// allows. `None` while it has no window open or isn't shown.
    fn preview_card(&self, task: Task) -> Option<TaskPreviewLayout> {
        let layout = self.taskbar_layout()?;
        let button = layout.task(task)?;
        let windows = self.task_windows(task);
        if windows.is_empty() {
            return None;
        }
        let bar = layout.bar;
        let from_above = self.popovers_from_above();
        let vertical_room = if from_above {
            self.height - bar.bottom() - 2 * MENU_MARGIN
        } else {
            bar.y() - 2 * MENU_MARGIN
        };
        let max_height = vertical_room - 2 * PADDING;
        if max_height < MIN_TILE_HEIGHT {
            return None;
        }
        let room = self.width - 2 * MENU_MARGIN - 2 * PADDING;
        let wanted = i32::try_from(windows.len()).unwrap_or(i32::MAX);
        let width = ((room + GAP) / wanted - GAP).clamp(MIN_TILE_WIDTH, TILE.0);
        let count = ((room + GAP) / (width + GAP)).clamp(1, wanted);
        let height = (width * TILE.1 / TILE.0).min(max_height);
        let card_width = count * (width + GAP) - GAP + 2 * PADDING;
        let card_height = height + 2 * PADDING;
        let center = button.x() + button.width() / 2;
        let x = (center - card_width / 2)
            .min(self.width - MENU_MARGIN - card_width)
            .max(MENU_MARGIN);
        // The bridge spans from the button's edge to the card's, over the
        // bar's inset and the gap, and across both, so the pointer never
        // leaves them on its way.
        let (y, bridge_y, bridge_bottom) = if from_above {
            let y = bar.bottom() + MENU_MARGIN;
            (y, button.bottom(), y)
        } else {
            let y = bar.y() - MENU_MARGIN - card_height;
            (y, y + card_height, button.y())
        };
        let card = Rect::new_clamped(x, y, card_width, card_height);
        let bridge_x = x.min(button.x());
        let bridge = Rect::new(
            bridge_x,
            bridge_y,
            (x + card_width).max(button.right()) - bridge_x,
            bridge_bottom - bridge_y,
        );
        let tiles = (0..)
            .zip(windows)
            .take(usize::try_from(count).unwrap_or(1))
            .map(|(index, id)| {
                let tile = Rect::new_clamped(
                    card.x() + PADDING + index * (width + GAP),
                    card.y() + PADDING,
                    width,
                    height,
                );
                (id, tile)
            })
            .collect();
        Some(TaskPreviewLayout {
            card,
            tiles,
            zone: bridge.map_or(card, |bridge| card.union(bridge)),
        })
    }

    /// Whether anything else holds the pointer or the screen, so no
    /// preview shows: a drag, an open popup or menu, the switcher, the
    /// Properties card or a region screenshot.
    fn previews_blocked(&self) -> bool {
        self.drag.is_some()
            || self.launcher_menu.is_some()
            || self.control_center.is_open()
            || self.switcher.is_some()
            || self.region.is_some()
            || self.context_menu().is_some()
            || self.desktop_properties().is_some()
    }

    /// The pointer moved to `x`, `y` at `now`, lighting what it hovers:
    /// onto a button with windows open, its preview is due a moment later,
    /// or shows at once in place of the one open; on the open card, its
    /// thumbnail lights; anywhere else, the preview goes.
    pub(super) fn hover_task_preview(&mut self, x: i32, y: i32, now: Instant) {
        if self.previews_blocked() {
            self.close_task_preview();
            return;
        }
        let task = self
            .hover
            .and_then(Hover::task)
            .filter(|&task| !self.task_windows(task).is_empty());
        if let Some(open) = self.task_preview.get() {
            let open = open.task;
            match task {
                Some(task) if task != open => {
                    self.damage_task_preview();
                    self.task_preview.open(TaskPreview {
                        task,
                        hovered: None,
                    });
                    self.damage_task_preview();
                }
                Some(_) => {
                    if let Some(preview) = self.task_preview.get_mut()
                        && preview.hovered.take().is_some()
                    {
                        self.damage_task_preview();
                    }
                }
                None => {
                    let layout = self.task_preview_layout();
                    if layout
                        .as_ref()
                        .is_some_and(|layout| layout.zone.contains(x, y))
                    {
                        let hovered = layout.and_then(|layout| layout.part_at(x, y));
                        if let Some(preview) = self.task_preview.get_mut()
                            && preview.hovered != hovered
                        {
                            preview.hovered = hovered;
                            self.damage_task_preview();
                        }
                    } else {
                        self.close_task_preview();
                    }
                }
            }
            return;
        }
        match task {
            Some(task) if self.preview_due.is_some_and(|(due, _)| due == task) => {}
            Some(task) => self.preview_due = Some((task, now + PREVIEW_DELAY)),
            None => self.preview_due = None,
        }
    }

    /// Moves the preview on to `now` from the tick `before`: one due shows
    /// while its button is still hovered, rising from when it was due, and
    /// it rises or fades, redrawn as it moves. Whether it still moves.
    pub(super) fn tick_task_preview(&mut self, now: Instant, before: Instant) -> bool {
        let reduced = self.style.reduced_motion;
        if let Some((task, due)) = self.preview_due
            && due <= now
        {
            self.preview_due = None;
            let hovered = self.hover.and_then(Hover::task) == Some(task);
            if hovered && !self.previews_blocked() && self.preview_card(task).is_some() {
                self.task_preview.open_at(
                    TaskPreview {
                        task,
                        hovered: None,
                    },
                    due,
                    reduced,
                );
                self.damage_task_preview();
            }
        }
        let from_above = self.popovers_from_above();
        let area = self
            .task_preview
            .drawn()
            .and_then(|preview| self.preview_card(preview.task))
            .map(|layout| layout.area(from_above));
        let (moving, moved) = self.task_preview.tick(now, before, reduced);
        if (moving || moved)
            && let Some(area) = area
        {
            self.popup_damage.add(area);
            if let Some(bar) = self.taskbar_bar()
                && area.intersect(bar).is_some()
            {
                self.popup_damage.add(bar);
            }
        }
        moving
    }

    /// When a preview the pointer rests for is due to show.
    pub(super) fn preview_deadline(&self) -> Option<Instant> {
        self.preview_due.map(|(_, due)| due)
    }

    /// Puts the preview away, fading out from the next tick, and forgets
    /// one due.
    pub(super) fn close_task_preview(&mut self) {
        self.preview_due = None;
        if self.task_preview.is_open() {
            self.damage_task_preview();
            self.task_preview.close(self.now);
            self.damage_task_preview();
        }
    }

    /// A press on `hit` while the preview is open: on it, it takes the
    /// press, and the primary button on a thumbnail shows its window and
    /// puts the preview away, or on its close button closes the window;
    /// anywhere else, it goes, and the press goes on to do what it does.
    pub(super) fn press_task_preview(
        &mut self,
        hit: Hit,
        button: MouseButton,
    ) -> ControlFlow<Option<ShellAction>> {
        if !self.task_preview.is_open() {
            return ControlFlow::Continue(());
        }
        let Hit::TaskPreview(part) = hit else {
            self.close_task_preview();
            return ControlFlow::Continue(());
        };
        if button != MouseButton::Left {
            return ControlFlow::Break(None);
        }
        ControlFlow::Break(match part {
            Some((id, true)) => Some(ShellAction::Close(id)),
            Some((id, false)) => {
                self.close_task_preview();
                self.raise(id);
                None
            }
            None => None,
        })
    }

    /// The open preview as it is before a change to the windows or the
    /// taskbar, for [`Self::follow_task_preview`] after it.
    pub(super) fn preview_before(&self) -> Option<PreviewBefore> {
        let preview = self.task_preview.get()?;
        Some(PreviewBefore {
            task: preview.task,
            windows: self.task_windows(preview.task),
            card: self.task_preview_layout()?.card,
        })
    }

    /// Keeps the open preview on what its windows became after a window
    /// opened, closed or changed app, as it was `before` with the taskbar
    /// laid out `layout`: on the button now first holding one of them
    /// while that button stays where the preview's was, redrawn; else it
    /// goes.
    pub(super) fn follow_task_preview(
        &mut self,
        before: Option<PreviewBefore>,
        layout: Option<&TaskbarLayout>,
    ) {
        let Some(before) = before else {
            return;
        };
        if !self.task_preview.is_open() {
            return;
        }
        self.damage_card(before.card);
        let was = layout.and_then(|layout| layout.task(before.task));
        let task = before
            .windows
            .iter()
            .find_map(|&id| self.task_of(id))
            .filter(|&task| {
                was.is_some() && self.taskbar_layout().and_then(|now| now.task(task)) == was
            });
        let Some(task) = task else {
            self.close_task_preview();
            return;
        };
        let changed = task != before.task || self.task_windows(task) != before.windows;
        if let Some(preview) = self.task_preview.get_mut()
            && changed
        {
            preview.task = task;
            preview.hovered = None;
        }
        self.damage_task_preview();
    }

    /// Redraws the preview, open or fading out, leaving its frosted glass
    /// as it was: with the whole taskbar when it reaches onto it.
    pub(super) fn damage_task_preview(&mut self) {
        if let Some(card) = self
            .task_preview
            .drawn()
            .and_then(|preview| self.preview_card(preview.task))
            .map(|layout| layout.card)
        {
            self.damage_card(card);
        }
    }
}
