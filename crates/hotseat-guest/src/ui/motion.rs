//! Short eased transitions, sampled at the time each frame is drawn.

use std::time::{Duration, Instant};

use tiny_skia::ColorU8;

use super::draw::mix;
use crate::damage::Rect;
use crate::shell::{to_f32, to_i32};

/// A small answer: a hover, a press, a popup fading in or out.
pub const FAST: Duration = Duration::from_millis(110);
/// A part moving into place: a window resizing, a thumb sliding.
pub const NORMAL: Duration = Duration::from_millis(160);
/// Something larger settling: a window opening or a scheme changing.
pub const SETTLE: Duration = Duration::from_millis(220);

/// Eases `t` in `0..=1` out: fast, then settling.
#[must_use]
pub fn ease_out_cubic(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

/// Eases `t` in `0..=1` in and out: gently at both ends, so a crossfade's
/// first frames show as much of it as its last.
#[must_use]
pub fn ease_in_out_quad(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        2.0 * t * t
    } else {
        1.0 - (2.0 - 2.0 * t).powi(2) / 2.0
    }
}

/// A value easing from `from` to `to` over `duration` from `start`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tween {
    from: f32,
    to: f32,
    start: Instant,
    duration: Duration,
}

impl Tween {
    /// A tween resting at `value`.
    #[must_use]
    pub fn settled(value: f32) -> Self {
        Self {
            from: value,
            to: value,
            start: Instant::now(),
            duration: Duration::ZERO,
        }
    }

    /// Eases to `target` over `duration` from `now`, starting from where it
    /// is at `now`, so a change mid-flight carries on smoothly.
    pub fn animate_to(&mut self, target: f32, now: Instant, duration: Duration) {
        *self = Self {
            from: self.value(now),
            to: target,
            start: now,
            duration,
        };
    }

    /// Eases to `target` from `now` unless it is already heading there.
    pub fn retarget(&mut self, target: f32, now: Instant, duration: Duration) {
        if (self.to - target).abs() >= f32::EPSILON {
            self.animate_to(target, now, duration);
        }
    }

    /// Its value at `now` while it heads for `target`, else `target`
    /// itself: a change no [`Self::retarget`] has seen yet shows settled,
    /// so what is drawn without a clock running is the end state.
    #[must_use]
    pub fn toward(&self, target: f32, now: Instant) -> f32 {
        if (self.to - target).abs() < f32::EPSILON {
            self.value(now)
        } else {
            target
        }
    }

    /// Ends it where it is heading.
    pub fn finish(&mut self) {
        *self = Self::settled(self.to);
    }

    /// Its value at `now`, eased out.
    #[must_use]
    pub fn value(&self, now: Instant) -> f32 {
        self.value_eased(now, ease_out_cubic)
    }

    /// Its value at `now`, eased by `ease`.
    #[must_use]
    pub fn value_eased(&self, now: Instant, ease: fn(f32) -> f32) -> f32 {
        if !self.is_active(now) {
            return self.to;
        }
        let elapsed = now.saturating_duration_since(self.start).as_secs_f32();
        let t = ease(elapsed / self.duration.as_secs_f32());
        self.from + (self.to - self.from) * t
    }

    /// Whether it is still on its way at `now`.
    #[must_use]
    pub fn is_active(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.start) < self.duration
    }
}

/// An opaque color easing to each new target it is given.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorFade {
    from: ColorU8,
    to: ColorU8,
    progress: Tween,
}

impl ColorFade {
    /// A fade resting at `color`.
    #[must_use]
    pub fn settled(color: ColorU8) -> Self {
        Self {
            from: color,
            to: color,
            progress: Tween::settled(1.0),
        }
    }

    /// Eases to `target` over `duration` from `now`, starting from the
    /// color it shows at `now`, unless it is already heading there.
    pub fn retarget(&mut self, target: ColorU8, now: Instant, duration: Duration) {
        if self.to != target {
            self.from = self.value(now);
            self.to = target;
            self.progress = Tween::settled(0.0);
            self.progress.animate_to(1.0, now, duration);
        }
    }

    /// Its color at `now` while it heads for `target`, else `target`
    /// itself, as [`Tween::toward`].
    #[must_use]
    pub fn toward(&self, target: ColorU8, now: Instant) -> ColorU8 {
        if self.to == target {
            self.value(now)
        } else {
            target
        }
    }

    /// Ends it on the color it is heading for.
    pub fn finish(&mut self) {
        *self = Self::settled(self.to);
    }

    /// Its color at `now`.
    #[must_use]
    pub fn value(&self, now: Instant) -> ColorU8 {
        if self.progress.is_active(now) {
            mix(self.from, self.to, self.progress.value(now))
        } else {
            self.to
        }
    }

    /// Whether it is still on its way at `now`.
    #[must_use]
    pub fn is_active(&self, now: Instant) -> bool {
        self.progress.is_active(now)
    }
}

/// A rectangle easing from one place and size to another, as a window
/// does when it is maximized, restored or snapped.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RectTween {
    from: Rect,
    to: Rect,
    progress: Tween,
}

impl RectTween {
    /// A tween resting at `rect`.
    #[must_use]
    pub fn settled(rect: Rect) -> Self {
        Self {
            from: rect,
            to: rect,
            progress: Tween::settled(1.0),
        }
    }

    /// Eases to `to` over `duration` from `now`, from where it is at `now`.
    pub fn retarget(&mut self, to: Rect, now: Instant, duration: Duration) {
        self.from = self.current(now);
        self.to = to;
        self.progress = Tween::settled(0.0);
        self.progress.animate_to(1.0, now, duration);
    }

    /// Ends it where it is heading.
    pub fn finish(&mut self) {
        *self = Self::settled(self.to);
    }

    /// Where it is at `now`.
    #[must_use]
    pub fn current(&self, now: Instant) -> Rect {
        if !self.progress.is_active(now) {
            return self.to;
        }
        let t = self.progress.value(now);
        let lerp = |from: i32, to: i32| to_i32((to_f32(from) + to_f32(to - from) * t).round());
        Rect::new_clamped(
            lerp(self.from.x(), self.to.x()),
            lerp(self.from.y(), self.to.y()),
            lerp(self.from.width(), self.to.width()),
            lerp(self.from.height(), self.to.height()),
        )
    }

    /// Where it is heading.
    #[must_use]
    pub const fn target(&self) -> Rect {
        self.to
    }

    /// Everything it covers on its way: where it started and where it ends.
    #[must_use]
    pub fn extent(&self) -> Rect {
        self.from.union(self.to)
    }

    /// Whether it is still on its way at `now`.
    #[must_use]
    pub fn is_active(&self, now: Instant) -> bool {
        self.progress.is_active(now)
    }
}

/// How quickly a smooth scroll closes on its target: the time it takes to
/// close all but `1/e` of the way, in seconds.
const SCROLL_TIME_CONSTANT: f32 = 0.045;
/// How close to its target a smooth scroll snaps onto it, in pixels.
const SCROLL_SNAP: f32 = 0.5;

/// A scroll offset that glides to each new target, closing on it
/// exponentially, the same fraction of the way in each moment, and snaps
/// onto it once it is within half a pixel, so it comes to rest exactly and
/// stops asking for frames.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SmoothScroll {
    current: f32,
    target: f32,
    /// When `current` was last moved on.
    at: Instant,
}

impl Default for SmoothScroll {
    fn default() -> Self {
        Self {
            current: 0.0,
            target: 0.0,
            at: Instant::now(),
        }
    }
}

impl SmoothScroll {
    /// Glides to `target` from `now`, from wherever it is. A target that
    /// isn't a number is ignored.
    pub fn scroll_to(&mut self, target: f32, now: Instant) {
        if !target.is_finite() {
            return;
        }
        if !self.is_active() {
            self.at = now;
        }
        self.target = target;
    }

    /// Heads for `target` from `now`: gliding there when `smooth`, as a
    /// wheel's notches do, else at once, as a touchpad's or Magic Mouse's
    /// scroll does, which the viewer's system already eased. Returns
    /// whether that moved it or where it heads, so it is drawn again: a
    /// glide cut short at the target it had moves it, though not its
    /// target.
    pub fn scroll(&mut self, target: f32, now: Instant, smooth: bool) -> bool {
        let before = (self.current.to_bits(), self.target.to_bits());
        if smooth {
            self.scroll_to(target, now);
        } else {
            self.jump_to(target);
        }
        (self.current.to_bits(), self.target.to_bits()) != before
    }

    /// Moves to `offset` at once, as dragging a scrollbar or `Home` does.
    /// An offset that isn't a number is ignored.
    pub fn jump_to(&mut self, offset: f32) {
        if !offset.is_finite() {
            return;
        }
        self.current = offset;
        self.target = offset;
    }

    /// Keeps it and its target within `0..=max`, at once. A `max` that
    /// isn't a number is ignored.
    pub fn clamp(&mut self, max: f32) {
        if !max.is_finite() {
            return;
        }
        let max = max.max(0.0);
        self.current = self.current.clamp(0.0, max);
        self.target = self.target.clamp(0.0, max);
    }

    /// Moves it on to `now`, and returns where it is.
    pub fn advance(&mut self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.at).as_secs_f32();
        self.at = now;
        if self.is_active() {
            let before = self.current;
            let step = 1.0 - (-elapsed / SCROLL_TIME_CONSTANT).exp();
            self.current += (self.target - self.current) * step;
            // Far out, a step can be finer than the float's own: one that
            // moves it nowhere lands it, rather than stall short.
            let stalled = elapsed > 0.0 && self.current.to_bits() == before.to_bits();
            if stalled || (self.target - self.current).abs() < SCROLL_SNAP {
                self.current = self.target;
            }
        }
        self.current
    }

    /// Where it is heading.
    #[must_use]
    pub const fn target(&self) -> f32 {
        self.target
    }

    /// Where it was when last moved on, in whole pixels.
    #[must_use]
    pub fn offset(&self) -> i32 {
        to_i32(self.current.round())
    }

    /// Whether it is still on its way.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.current.to_bits() != self.target.to_bits()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::draw::rgb;

    #[test]
    fn a_tween_eases_out_and_retargets_from_where_it_is() {
        let start = Instant::now();
        let mut tween = Tween::settled(0.0);
        assert!(!tween.is_active(start));
        tween.animate_to(1.0, start, Duration::from_millis(100));
        let half = start + Duration::from_millis(50);
        assert!(tween.is_active(half));
        let midway = tween.value(half);
        assert!((0.8..0.9).contains(&midway), "eased out: {midway}");
        tween.animate_to(0.0, half, Duration::from_millis(100));
        assert!((tween.value(half) - midway).abs() < f32::EPSILON, "no jump");
        let done = half + Duration::from_millis(100);
        assert!(!tween.is_active(done));
        assert!(tween.value(done).abs() < f32::EPSILON);
    }

    #[test]
    fn a_color_fade_mixes_on_its_way_and_settles_on_the_target() {
        let start = Instant::now();
        let (blue, red) = (rgb(0, 0, 255), rgb(255, 0, 0));
        let mut fade = ColorFade::settled(blue);
        assert_eq!(
            fade.toward(red, start),
            red,
            "unticked, it shows the target"
        );
        fade.retarget(red, start, Duration::from_millis(100));
        let half = start + Duration::from_millis(50);
        assert!(fade.is_active(half));
        let midway = fade.value(half);
        assert!(
            midway.red() > 128 && midway.red() < 255 && midway.blue() > 0,
            "eased out, between the two: {midway:?}"
        );
        fade.retarget(red, half, Duration::from_millis(100));
        assert_eq!(fade.value(half), midway, "the same target doesn't restart");
        let done = start + Duration::from_millis(100);
        assert!(!fade.is_active(done));
        assert_eq!(fade.value(done), red);
    }

    #[test]
    fn a_rect_tween_glides_between_frames_and_retargets_without_a_jump() {
        let start = Instant::now();
        let small = Rect::new_clamped(100, 100, 400, 300);
        let full = Rect::new_clamped(0, 0, 1000, 800);
        let mut tween = RectTween::settled(small);
        assert_eq!(tween.current(start), small);
        tween.retarget(full, start, NORMAL);
        let half = start + NORMAL / 2;
        let midway = tween.current(half);
        assert!(tween.is_active(half));
        assert!(midway.x() < 100 && midway.x() > 0, "{midway:?}");
        assert!(midway.width() > 400 && midway.width() < 1000, "{midway:?}");
        assert_eq!(tween.extent(), full);
        tween.retarget(small, half, NORMAL);
        assert_eq!(tween.current(half), midway, "no jump");
        assert_eq!(tween.current(half + NORMAL), small);
        assert!(!tween.is_active(half + NORMAL));
        tween.retarget(full, half + NORMAL, NORMAL);
        tween.finish();
        assert_eq!(tween.current(half + NORMAL), full);
    }

    #[test]
    fn a_smooth_scroll_closes_in_and_comes_to_rest_exactly() {
        let start = Instant::now();
        let mut scroll = SmoothScroll::default();
        scroll.jump_to(0.0);
        scroll.advance(start);
        assert!(!scroll.is_active());
        scroll.scroll_to(100.0, start);
        assert!(scroll.is_active());
        let first = scroll.advance(start + Duration::from_millis(16));
        assert!(
            (20.0..40.0).contains(&first),
            "a frame closes a share: {first}"
        );
        let second = scroll.advance(start + Duration::from_millis(32));
        assert!(second > first && second < 100.0);
        let mut now = start + Duration::from_millis(32);
        while scroll.is_active() {
            now += Duration::from_millis(16);
            scroll.advance(now);
            assert!(now < start + Duration::from_secs(1), "it settles");
        }
        assert_eq!(scroll.offset(), 100);
        assert_eq!(scroll.target().to_bits(), 100.0_f32.to_bits());
        // The same steps over the same times land in the same place.
        let mut again = SmoothScroll::default();
        again.jump_to(0.0);
        again.scroll_to(100.0, start);
        assert!((again.advance(start + Duration::from_millis(16)) - first).abs() < f32::EPSILON);
        again.jump_to(40.0);
        assert!(!again.is_active());
        assert_eq!(again.offset(), 40);
        again.scroll_to(500.0, now);
        again.clamp(200.0);
        assert_eq!(again.target().to_bits(), 200.0_f32.to_bits());
    }

    #[test]
    fn a_scroll_says_whether_it_moved_and_one_at_once_ends_a_glide() {
        let start = Instant::now();
        let mut scroll = SmoothScroll::default();
        scroll.jump_to(0.0);
        assert!(scroll.scroll(100.0, start, true), "a new target");
        assert!(!scroll.scroll(100.0, start, true), "the same target");
        scroll.advance(start + Duration::from_millis(16));
        assert!(scroll.is_active());
        // At the same target, at once: the glide ends there.
        assert!(scroll.scroll(100.0, start, false));
        assert!(!scroll.is_active());
        assert_eq!(scroll.offset(), 100);
        assert!(!scroll.scroll(100.0, start, false), "nowhere to go");
    }

    #[test]
    fn a_smooth_scroll_far_out_still_comes_to_rest_and_ignores_non_numbers() {
        let start = Instant::now();
        let mut scroll = SmoothScroll::default();
        // Floats 8 apart: a frame's share of the way is finer than that.
        let far = 100_000_000.0_f32;
        let next = f32::from_bits(far.to_bits() + 1);
        scroll.jump_to(far);
        scroll.scroll_to(next, start);
        scroll.advance(start + Duration::from_millis(16));
        assert!(!scroll.is_active());
        assert_eq!(scroll.target().to_bits(), next.to_bits());

        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            scroll.scroll_to(bad, start);
            scroll.jump_to(bad);
            scroll.clamp(bad);
            assert_eq!(scroll.target().to_bits(), next.to_bits());
            assert!(!scroll.is_active());
        }
    }
}
