//! How the shell's popovers off the taskbar, the Start menu, the Control
//! Center and a taskbar button's preview, come and go: each rises
//! [`POPOVER_RISE`] pixels from the taskbar's side into place as it fades
//! in, and sinks back as it fades out. Settled open or closed, nothing
//! runs.

use std::time::{Duration, Instant};

use super::SHADOW_EXTENT;
use crate::damage::Rect;
use crate::shell::{to_f32, to_i32};
use crate::ui::motion::{FAST, Tween};

/// How far from its place, toward the taskbar, a popover starts rising
/// and ends sinking.
pub const POPOVER_RISE: i32 = 8;
/// How far a popover's shadow reaches past its card.
pub(super) const POPOVER_SHADOW: i32 = SHADOW_EXTENT;
/// How long a popover takes to rise into place, and to sink and fade out.
pub(super) const POPOVER_OPEN: Duration = Duration::from_millis(140);
pub(super) const POPOVER_CLOSE: Duration = FAST;

/// How far a popover has risen into place, from 0, closed, to 1, open.
#[derive(Debug, Clone, Copy)]
pub(super) struct Rise(Tween);

impl Default for Rise {
    fn default() -> Self {
        Self(Tween::settled(0.0))
    }
}

impl Rise {
    /// How far it has risen at `now`, heading in if `open`, else out. A
    /// change no tick has seen yet shows settled.
    pub(super) fn value(&self, open: bool, now: Instant) -> f32 {
        self.0.toward(target(open), now)
    }

    /// Heads in if `open`, else out, from where it is at `now`; whether it
    /// still moves at `now`, and whether it did at `before`, the last
    /// tick, so the frame it ends on is drawn too. Under `reduced_motion`,
    /// it settles at once on the target state.
    pub(super) fn tick(
        &mut self,
        open: bool,
        now: Instant,
        before: Instant,
        reduced_motion: bool,
    ) -> (bool, bool) {
        let to = target(open);
        if reduced_motion {
            let moved = (self.0.value(before) - to).abs() >= f32::EPSILON;
            self.0 = Tween::settled(to);
            return (false, moved);
        }
        let duration = if open { POPOVER_OPEN } else { POPOVER_CLOSE };
        self.0.retarget(to, now, duration);
        (self.0.is_active(now), self.0.is_active(before))
    }

    /// Whether it has risen at all at `now`: a popover closed before then
    /// has nothing to fade out.
    pub(super) fn is_shown(&self, now: Instant) -> bool {
        self.0.value(now) > 0.0
    }

    /// Ends it settled in if `open`, else out, whether or not a tick has
    /// turned it that way yet.
    pub(super) fn finish(&mut self, open: bool) {
        self.0 = Tween::settled(target(open));
    }
}

const fn target(open: bool) -> f32 {
    if open { 1.0 } else { 0.0 }
}

/// A popover's state: the open one, or the one just closed, kept only
/// while it fades out, and how far it has risen.
#[derive(Debug, Clone)]
pub(super) struct Popover<T> {
    open: Option<T>,
    closing: Option<T>,
    rise: Rise,
}

impl<T> Default for Popover<T> {
    fn default() -> Self {
        Self {
            open: None,
            closing: None,
            rise: Rise::default(),
        }
    }
}

impl<T> Popover<T> {
    /// The open popover.
    pub(super) const fn get(&self) -> Option<&T> {
        self.open.as_ref()
    }

    pub(super) const fn get_mut(&mut self) -> Option<&mut T> {
        self.open.as_mut()
    }

    pub(super) const fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// The popover to draw: the open one, or the one fading out.
    pub(super) const fn drawn(&self) -> Option<&T> {
        match &self.open {
            Some(open) => Some(open),
            None => self.closing.as_ref(),
        }
    }

    /// Opens `popover`: one fading out gives way, and it rises from where
    /// that one had faded to.
    pub(super) fn open(&mut self, popover: T) {
        self.closing = None;
        self.open = Some(popover);
    }

    /// Opens `popover` as of `at`, rising from then rather than from the
    /// next tick: one a timer opens rises from when it was due, so a tick
    /// late for it finds it as far along as it should be.
    pub(super) fn open_at(&mut self, popover: T, at: Instant, reduced_motion: bool) {
        self.open(popover);
        self.rise.tick(true, at, at, reduced_motion);
    }

    /// Closes it at `now`: at once for everything but drawing, which fades
    /// it out from the next tick, if it had risen at all. Returns whether
    /// it was open.
    pub(super) fn close(&mut self, now: Instant) -> bool {
        let Some(open) = self.open.take() else {
            return false;
        };
        if self.rise.is_shown(now) {
            self.closing = Some(open);
        }
        true
    }

    /// How far it has risen into place at `now`.
    pub(super) fn rise(&self, now: Instant) -> f32 {
        self.rise.value(self.is_open(), now)
    }

    /// Moves its rise on to `now` from the tick `before`; whether it moves
    /// now, and whether it moved then. A popover faded out is let go.
    pub(super) fn tick(
        &mut self,
        now: Instant,
        before: Instant,
        reduced_motion: bool,
    ) -> (bool, bool) {
        let moving = self.rise.tick(self.is_open(), now, before, reduced_motion);
        if !moving.0 && self.open.is_none() {
            self.closing = None;
        }
        moving
    }

    /// Ends its rise or fade where it is heading: risen when open, else
    /// gone.
    pub(super) fn finish(&mut self) {
        self.rise.finish(self.is_open());
        self.closing = None;
    }

    /// Forgets it at once, open or fading out.
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}

/// How far below its place, or above it when the taskbar is at the top,
/// a popover risen `rise` of the way is drawn.
#[must_use]
pub fn rise_offset(rise: f32, from_above: bool) -> i32 {
    let offset = to_i32(((1.0 - rise) * to_f32(POPOVER_RISE)).round());
    if from_above { -offset } else { offset }
}

/// Where a popover with `card` draws: its shadow, `shadow` pixels around
/// it, and the room it rises through, below it or above it when it rises
/// `from_above`.
#[must_use]
pub fn rise_area(card: Rect, shadow: i32, from_above: bool) -> Rect {
    let area = card.outset(shadow);
    let top = if from_above {
        area.y() - POPOVER_RISE
    } else {
        area.y()
    };
    Rect::new_clamped(area.x(), top, area.width(), area.height() + POPOVER_RISE)
}
