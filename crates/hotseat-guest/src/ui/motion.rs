//! Short eased transitions, sampled at the time each frame is drawn.

use std::time::{Duration, Instant};

use tiny_skia::ColorU8;

use super::draw::mix;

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
}
