//! Screenshots. `PrintScreen` takes the whole screen at once;
//! `Ctrl+Shift+4` and the Control Center's `Screenshot` start a region
//! screenshot: the screen dims under a crosshair, a drag with the primary
//! button selects a rectangle, bright under the scrim with its size in a
//! badge, and letting go takes it. `Escape` or the secondary button
//! cancels it, as a drag too small to be one does. While it runs it takes
//! every press, move and key, so nothing beneath sees them; the releases
//! of keys pressed before it still reach the apps that saw the presses.

use std::ops::ControlFlow;

use hotseat_proto::{InputEvent, MouseButton};

use super::{ShellAction, WindowManager};
use crate::damage::Rect;

/// The cursor while a region is selected.
const CROSSHAIR_CURSOR: &str = "crosshair";
/// The smallest region taken, either way: a smaller drag is a slip.
pub const MIN_REGION: i32 = 4;
/// The size badge's height, and the widest it is, its longest size
/// included.
pub const REGION_BADGE_HEIGHT: i32 = 22;
pub const REGION_BADGE_MAX_WIDTH: i32 = 120;
/// The gap between the selection and its badge, and between the badge and
/// the screen's edges.
const REGION_BADGE_GAP: i32 = 8;
/// How far the selection's border and corner ticks reach out of it.
pub const REGION_EDGE: i32 = 3;

/// A region screenshot under way: where its drag started, once it did,
/// and where the pointer is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RegionSelect {
    start: Option<(i32, i32)>,
    pointer: (i32, i32),
}

impl WindowManager {
    /// Whether a region screenshot is under way.
    #[must_use]
    pub const fn is_selecting_region(&self) -> bool {
        self.region.is_some()
    }

    /// The region selected so far, on the screen.
    #[must_use]
    pub fn region_selection(&self) -> Option<Rect> {
        let RegionSelect { start, pointer } = self.region?;
        let (x, y) = start?;
        let screen = Rect::new_clamped(0, 0, self.width, self.height);
        Rect::new(
            x.min(pointer.0),
            y.min(pointer.1),
            (x - pointer.0).abs(),
            (y - pointer.1).abs(),
        )?
        .intersect(screen)
    }

    /// Where the selection's size badge `width` wide goes: under its
    /// bottom-right corner, else over its top, else inside it, and always
    /// on the screen.
    #[must_use]
    pub fn region_badge(&self, width: i32) -> Option<Rect> {
        let selection = self.region_selection()?;
        let fits_below =
            selection.bottom() + REGION_BADGE_GAP + REGION_BADGE_HEIGHT + REGION_BADGE_GAP
                <= self.height;
        let fits_above = selection.y() - REGION_BADGE_GAP - REGION_BADGE_HEIGHT >= REGION_BADGE_GAP;
        let y = if fits_below {
            selection.bottom() + REGION_BADGE_GAP
        } else if fits_above {
            selection.y() - REGION_BADGE_GAP - REGION_BADGE_HEIGHT
        } else {
            selection.bottom() - REGION_BADGE_GAP - REGION_BADGE_HEIGHT
        };
        let x = (selection.right() - width)
            .min(self.width - REGION_BADGE_GAP - width)
            .max(REGION_BADGE_GAP);
        Some(Rect::new_clamped(x, y, width, REGION_BADGE_HEIGHT))
    }

    /// Starts a region screenshot, closing the shell's popovers: not while
    /// a drag is under way, nor in borderless chrome.
    pub(super) fn begin_region_screenshot(&mut self) {
        if self.drag.is_some() || self.is_borderless() {
            return;
        }
        self.dismiss_switcher();
        self.close_launcher_menu();
        self.close_context_menu();
        self.close_control_center();
        self.close_volume_popover();
        self.clear_hover();
        self.tooltip.cancel();
        self.region = Some(RegionSelect {
            start: None,
            pointer: self.pointer,
        });
        self.cursor = CROSSHAIR_CURSOR;
        self.damage.add_all();
    }

    /// Ends the region screenshot, its scrim gone from the next frame.
    pub(super) fn end_region_screenshot(&mut self) {
        if self.region.take().is_some() {
            self.damage.add_all();
            let (x, y) = self.pointer;
            let hit = self.hit_test(x, y);
            self.update_hover(hit);
        }
    }

    /// Takes `event` while a region screenshot is under way, the release
    /// of a key aside: what it selects, takes or cancels.
    pub(super) fn region_input(&mut self, event: &InputEvent) -> ControlFlow<Option<ShellAction>> {
        let Some(region) = self.region else {
            return ControlFlow::Continue(());
        };
        let action = match *event {
            InputEvent::PointerMove { x, y } => {
                self.move_region(i32::from(x), i32::from(y));
                None
            }
            InputEvent::PointerDown { x, y, button } => {
                let at = (i32::from(x), i32::from(y));
                if button == MouseButton::Left && region.start.is_none() {
                    self.pointer = at;
                    self.region = Some(RegionSelect {
                        start: Some(at),
                        pointer: at,
                    });
                } else if button == MouseButton::Right {
                    self.end_region_screenshot();
                }
                None
            }
            InputEvent::PointerUp { x, y, button } => {
                if button != MouseButton::Left || region.start.is_none() {
                    return ControlFlow::Break(None);
                }
                self.move_region(i32::from(x), i32::from(y));
                let selection = self.region_selection();
                self.end_region_screenshot();
                selection
                    .filter(|rect| rect.width() >= MIN_REGION && rect.height() >= MIN_REGION)
                    .map(|rect| ShellAction::Screenshot(Some(rect)))
            }
            InputEvent::Wheel { .. } => None,
            InputEvent::KeyDown { ref code, .. } => {
                self.modifiers.update(code, true);
                match code.as_str() {
                    "Escape" => {
                        self.end_region_screenshot();
                        None
                    }
                    "PrintScreen" => {
                        self.end_region_screenshot();
                        Some(ShellAction::Screenshot(None))
                    }
                    _ => None,
                }
            }
            InputEvent::KeyUp { .. } => return ControlFlow::Continue(()),
        };
        ControlFlow::Break(action)
    }

    /// The pointer moved to `x`, `y` during a region screenshot: the
    /// selection follows it, redrawn where it was and is.
    fn move_region(&mut self, x: i32, y: i32) {
        self.damage_region();
        self.pointer = (x, y);
        if let Some(region) = &mut self.region {
            region.pointer = (x, y);
        }
        self.damage_region();
    }

    /// Redraws the selection, its border and its badge.
    fn damage_region(&mut self) {
        let badge = self.region_badge(REGION_BADGE_MAX_WIDTH);
        if let Some(selection) = self.region_selection() {
            self.damage.add(selection.outset(REGION_EDGE));
        }
        if let Some(badge) = badge {
            self.damage.add(badge);
        }
    }
}
