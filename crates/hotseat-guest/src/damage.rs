//! Screen geometry and damage: which parts of the screen changed since the
//! last frame, so the renderer redraws and the encoder sends only those.

/// Most rectangles a frame's damage keeps. Past this, the two closest
/// rectangles merge, trading a little overdraw for fewer tiles.
pub const MAX_DAMAGE_RECTS: usize = 16;

/// A non-empty rectangle in screen pixels. `x` and `y` may be negative
/// (a window dragged partly off the screen); width and height are at
/// least 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl Rect {
    /// A rectangle, or `None` when it is empty.
    #[must_use]
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Option<Self> {
        if width > 0 && height > 0 {
            Some(Self {
                x,
                y,
                width,
                height,
            })
        } else {
            None
        }
    }

    /// A rectangle whose width and height are raised to at least 1, for
    /// layout that must always produce something to hit or draw.
    #[must_use]
    pub const fn new_clamped(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width: if width > 0 { width } else { 1 },
            height: if height > 0 { height } else { 1 },
        }
    }

    /// The left edge.
    #[must_use]
    pub const fn x(self) -> i32 {
        self.x
    }

    /// The top edge.
    #[must_use]
    pub const fn y(self) -> i32 {
        self.y
    }

    /// The width, at least 1.
    #[must_use]
    pub const fn width(self) -> i32 {
        self.width
    }

    /// The height, at least 1.
    #[must_use]
    pub const fn height(self) -> i32 {
        self.height
    }

    /// One past the right edge.
    #[must_use]
    pub const fn right(self) -> i32 {
        self.x.saturating_add(self.width)
    }

    /// One past the bottom edge.
    #[must_use]
    pub const fn bottom(self) -> i32 {
        self.y.saturating_add(self.height)
    }

    /// The number of pixels it covers.
    #[must_use]
    pub fn area(self) -> u64 {
        u64::from(self.width.unsigned_abs()) * u64::from(self.height.unsigned_abs())
    }

    /// Whether the point is inside.
    #[must_use]
    pub const fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }

    /// The overlap of two rectangles, or `None` when they don't overlap.
    #[must_use]
    pub fn intersect(self, other: Self) -> Option<Self> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        Self::new(
            x,
            y,
            self.right().min(other.right()).saturating_sub(x),
            self.bottom().min(other.bottom()).saturating_sub(y),
        )
    }

    /// The smallest rectangle covering both.
    #[must_use]
    pub fn union(self, other: Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Self::new_clamped(
            x,
            y,
            self.right().max(other.right()).saturating_sub(x),
            self.bottom().max(other.bottom()).saturating_sub(y),
        )
    }

    /// Grown by `by` pixels on every side.
    #[must_use]
    pub fn outset(self, by: i32) -> Self {
        let grow = by.saturating_mul(2);
        Self::new_clamped(
            self.x.saturating_sub(by),
            self.y.saturating_sub(by),
            self.width.saturating_add(grow),
            self.height.saturating_add(grow),
        )
    }

    /// Shrunk by `by` pixels on every side, never below 1 by 1.
    #[must_use]
    pub fn inset(self, by: i32) -> Self {
        self.outset(by.saturating_neg())
    }

    /// Moved by `dx`, `dy`.
    #[must_use]
    pub const fn translate(self, dx: i32, dy: i32) -> Self {
        Self {
            x: self.x.saturating_add(dx),
            y: self.y.saturating_add(dy),
            width: self.width,
            height: self.height,
        }
    }

    /// Multiplied by `factor`, at least 1: screen pixels as buffer pixels
    /// at that scale.
    #[must_use]
    pub const fn scale(self, factor: i32) -> Self {
        let factor = if factor > 1 { factor } else { 1 };
        Self {
            x: self.x.saturating_mul(factor),
            y: self.y.saturating_mul(factor),
            width: self.width.saturating_mul(factor),
            height: self.height.saturating_mul(factor),
        }
    }

    /// Whether the rectangles overlap or share an edge, so their union
    /// covers nothing that neither covers along that edge.
    const fn touches(self, other: Self) -> bool {
        self.x <= other.right()
            && other.x <= self.right()
            && self.y <= other.bottom()
            && other.y <= self.bottom()
    }
}

/// The share of a `width` by `height` screen that `rects` cover, from 0 to
/// 1. Overlapping rectangles count once per rectangle, capped at 1.
#[must_use]
pub fn area_ratio(rects: &[Rect], width: u32, height: u32) -> f64 {
    if width == 0 || height == 0 {
        return 0.0;
    }
    let screen = f64::from(width) * f64::from(height);
    let covered: f64 = rects
        .iter()
        .map(|rect| f64::from(rect.width) * f64::from(rect.height))
        .sum();
    (covered / screen).min(1.0)
}

/// Collects the damage of one frame: clips it to the screen, merges
/// rectangles that touch, and keeps at most [`MAX_DAMAGE_RECTS`].
///
/// When nothing changed it holds nothing, and [`DamageTracker::take`]
/// returns an empty `Vec`: an idle screen costs no redraw and no frame.
#[derive(Debug, Clone)]
pub struct DamageTracker {
    screen: Rect,
    rects: Vec<Rect>,
}

impl DamageTracker {
    /// An empty tracker for a `width` by `height` screen.
    #[must_use]
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            screen: screen_rect(width, height),
            rects: Vec::new(),
        }
    }

    /// Resizes the screen, which damages all of it.
    pub fn resize(&mut self, width: u16, height: u16) {
        self.screen = screen_rect(width, height);
        self.add_all();
    }

    /// Damages the whole screen.
    pub fn add_all(&mut self) {
        self.rects.clear();
        self.rects.push(self.screen);
    }

    /// Damages `rect`, clipped to the screen.
    pub fn add(&mut self, rect: Rect) {
        let Some(mut rect) = rect.intersect(self.screen) else {
            return;
        };
        // Absorb every rectangle the new one touches. A union can reach
        // rectangles the original didn't, so scan again after each merge.
        while let Some(index) = self.rects.iter().position(|other| other.touches(rect)) {
            rect = rect.union(self.rects.swap_remove(index));
        }
        if self.rects.len() < MAX_DAMAGE_RECTS {
            self.rects.push(rect);
            return;
        }
        // Full: merge with the rectangle whose union wastes the fewest
        // pixels, then add that union back through the same path.
        let closest = self
            .rects
            .iter()
            .enumerate()
            .min_by_key(|(_, other)| other.union(rect).area().saturating_sub(other.area()))
            .map(|(index, _)| index);
        if let Some(index) = closest {
            let merged = rect.union(self.rects.swap_remove(index));
            self.add(merged);
        }
    }

    /// Whether nothing changed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }

    /// The damage so far.
    #[must_use]
    pub fn rects(&self) -> &[Rect] {
        &self.rects
    }

    /// The share of the screen damaged so far, from 0 to 1.
    #[must_use]
    pub fn area_ratio(&self) -> f64 {
        area_ratio(
            &self.rects,
            self.screen.width.unsigned_abs(),
            self.screen.height.unsigned_abs(),
        )
    }

    /// Returns the damage and starts the next frame with none.
    pub fn take(&mut self) -> Vec<Rect> {
        std::mem::take(&mut self.rects)
    }
}

fn screen_rect(width: u16, height: u16) -> Rect {
    Rect::new_clamped(0, 0, i32::from(width), i32::from(height))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect::new(x, y, width, height).expect("non-empty")
    }

    #[test]
    fn empty_rectangles_do_not_exist() {
        assert_eq!(Rect::new(0, 0, 0, 10), None);
        assert_eq!(Rect::new(0, 0, 10, -1), None);
        assert_eq!(rect(1, 2, 3, 4).intersect(rect(4, 2, 3, 4)), None);
    }

    #[test]
    fn idle_frames_have_no_damage() {
        let mut damage = DamageTracker::new(800, 600);
        assert_eq!(damage.take(), []);
        damage.add(rect(10, 10, 20, 20));
        assert_eq!(damage.take(), vec![rect(10, 10, 20, 20)]);
        assert_eq!(damage.take(), []);
        assert!(damage.is_empty());
    }

    #[test]
    fn damage_is_clipped_to_the_screen() {
        let mut damage = DamageTracker::new(100, 100);
        damage.add(rect(-50, 90, 80, 80));
        damage.add(rect(200, 200, 10, 10));
        assert_eq!(damage.rects(), [rect(0, 90, 30, 10)]);
    }

    #[test]
    fn touching_and_overlapping_rectangles_merge() {
        let mut damage = DamageTracker::new(1000, 1000);
        damage.add(rect(0, 0, 10, 10));
        damage.add(rect(10, 0, 10, 10));
        damage.add(rect(100, 100, 10, 10));
        damage.add(rect(5, 5, 10, 10));
        let mut rects = damage.take();
        rects.sort_by_key(|rect| (rect.x(), rect.y()));
        assert_eq!(rects, vec![rect(0, 0, 20, 15), rect(100, 100, 10, 10)]);
    }

    #[test]
    fn a_union_that_reaches_a_third_rectangle_absorbs_it() {
        let mut damage = DamageTracker::new(1000, 1000);
        damage.add(rect(0, 0, 10, 10));
        damage.add(rect(50, 50, 10, 10));
        // Touches only the first, but the union covers the second.
        damage.add(rect(10, 0, 50, 60));
        assert_eq!(damage.rects(), [rect(0, 0, 60, 60)]);
    }

    #[test]
    fn fragment_count_stays_bounded_and_covers_all_damage() {
        let mut damage = DamageTracker::new(2000, 2000);
        let added: Vec<Rect> = (0..100)
            .map(|i| rect((i % 10) * 200, (i / 10) * 200, 5, 5))
            .collect();
        for &rect in &added {
            damage.add(rect);
        }
        let rects = damage.rects();
        assert!(rects.len() <= MAX_DAMAGE_RECTS);
        for rect in added {
            assert!(
                rects.iter().any(|kept| kept.intersect(rect) == Some(rect)),
                "{rect:?} lost"
            );
        }
    }

    #[test]
    fn arithmetic_at_the_edges_of_i32_saturates_instead_of_overflowing() {
        let low = rect(i32::MIN, i32::MIN, 1, 1);
        let high = rect(i32::MAX - 1, i32::MAX - 1, 1, 1);
        assert_eq!(low.intersect(high), None);
        let both = low.union(high);
        assert_eq!((both.x(), both.y()), (i32::MIN, i32::MIN));
        assert_eq!((both.width(), both.height()), (i32::MAX, i32::MAX));
        let grown = low.outset(i32::MAX);
        assert_eq!((grown.x(), grown.width()), (i32::MIN, i32::MAX));
        assert_eq!(high.inset(i32::MIN), high.outset(i32::MAX));
        assert_eq!(both.inset(i32::MAX).width(), 1);

        let mut damage = DamageTracker::new(100, 100);
        damage.add(both);
        damage.add(grown);
        damage.add(rect(-5, -5, i32::MAX, i32::MAX));
        assert_eq!(damage.rects(), [rect(0, 0, 100, 100)]);
    }

    #[test]
    fn area_ratio_reports_the_damaged_share() {
        let mut damage = DamageTracker::new(100, 100);
        damage.add(rect(0, 0, 50, 50));
        assert!((damage.area_ratio() - 0.25).abs() < f64::EPSILON);
        damage.add_all();
        assert!((damage.area_ratio() - 1.0).abs() < f64::EPSILON);
    }
}
