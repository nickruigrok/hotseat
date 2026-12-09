//! The controls the built-in apps are made of, drawn immediate-mode: each
//! frame draws every control and records where it can be clicked, and the
//! next click is matched against those rectangles.

use tiny_skia::{ColorU8, LineCap, LineJoin, PathBuilder, Pixmap, Stroke, Transform};

use super::draw::{
    self, BADGE, BODY, HEADING, LabelCache, STRONG, WHITE, mix, pixmap_height, pixmap_width, rgb,
    with_alpha,
};
use crate::damage::Rect;
use crate::shell::{Palette, TextStyle, to_f32};

/// A card's corner radius.
pub const CARD_RADIUS: f32 = 10.0;
/// A control's corner radius.
pub const CONTROL_RADIUS: f32 = 7.0;
/// The height of buttons and segmented controls.
pub const CONTROL_HEIGHT: i32 = 28;
/// A toggle switch's size.
pub const TOGGLE_SIZE: (i32, i32) = (38, 22);
/// A sidebar entry's height.
pub const NAV_ITEM_HEIGHT: i32 = 34;

/// A faint shadow line under raised controls, and a toggle's knob shadow.
const RAISED_EDGE: ColorU8 = ColorU8::from_rgba(0, 0, 0, 31);
/// The hairline around raised parts in the light scheme.
const LIGHT_EDGE: ColorU8 = ColorU8::from_rgba(0, 0, 0, 15);

/// Draws controls into a pixmap and records their click targets.
#[derive(Debug)]
pub struct Ui<'a, A> {
    pixmap: &'a mut Pixmap,
    labels: &'a mut LabelCache,
    /// The colors.
    pub palette: Palette,
    /// Where the pixmap's top-left corner sits in the window.
    origin: (i32, i32),
    /// The part of the window the pixmap shows; nothing outside is hit.
    clip: Rect,
    /// The pointer, in window coordinates.
    pointer: Option<(i32, i32)>,
    hits: &'a mut Vec<(Rect, A)>,
}

impl<'a, A: Copy> Ui<'a, A> {
    /// Draws into `pixmap`, shown at `origin` in the window and visible
    /// within `clip`; click targets go to `hits`, in window coordinates.
    pub fn new(
        pixmap: &'a mut Pixmap,
        labels: &'a mut LabelCache,
        palette: Palette,
        origin: (i32, i32),
        clip: Rect,
        pointer: Option<(i32, i32)>,
        hits: &'a mut Vec<(Rect, A)>,
    ) -> Self {
        Self {
            pixmap,
            labels,
            palette,
            origin,
            clip,
            pointer,
            hits,
        }
    }

    /// The pixmap being drawn.
    pub fn pixmap(&mut self) -> &mut Pixmap {
        self.pixmap
    }

    /// Records `rect` as a click target for `action`, and whether the
    /// pointer is over it.
    pub fn hit(&mut self, rect: Rect, action: A) -> bool {
        let Some(visible) = rect
            .translate(self.origin.0, self.origin.1)
            .intersect(self.clip)
        else {
            return false;
        };
        self.hits.push((visible, action));
        self.pointer.is_some_and(|(x, y)| visible.contains(x, y))
    }

    /// Fills `rect` with rounded corners.
    pub fn fill(&mut self, rect: Rect, radius: f32, color: ColorU8) {
        draw::fill_rounded(self.pixmap, rect, [radius; 4], color, Transform::identity());
    }

    /// A one pixel line just inside `rect`'s rounded edge.
    pub fn outline(&mut self, rect: Rect, radius: f32, color: ColorU8) {
        draw::stroke_rounded(
            self.pixmap,
            rect,
            [radius; 4],
            1.0,
            color,
            Transform::identity(),
        );
    }

    /// `text` with its top-left corner at `x`, `y`, cut to `max_width`;
    /// its size, or nothing when nothing fits.
    pub fn label(
        &mut self,
        text: &str,
        (x, y): (i32, i32),
        style: TextStyle,
        color: ColorU8,
        max_width: i32,
    ) -> (i32, i32) {
        match self.labels.get(text, style, color, max_width) {
            Some(label) => {
                draw::blit(self.pixmap, label, x, y);
                (pixmap_width(label), pixmap_height(label))
            }
            None => (0, 0),
        }
    }

    /// `text` from `x`, its capital letters centered on `center_y`, cut to
    /// `max_width`; its width, or 0 when nothing fits.
    pub fn label_centered(
        &mut self,
        text: &str,
        (x, center_y): (i32, i32),
        style: TextStyle,
        color: ColorU8,
        max_width: i32,
    ) -> i32 {
        match self.labels.get(text, style, color, max_width) {
            Some(label) => {
                draw::blit(self.pixmap, label, x, center_y - pixmap_height(label) / 2);
                pixmap_width(label)
            }
            None => 0,
        }
    }

    /// `text` centered vertically in `rect`, from its left edge or
    /// centered in it too.
    pub fn label_in(
        &mut self,
        text: &str,
        rect: Rect,
        style: TextStyle,
        color: ColorU8,
        center: bool,
    ) {
        let Some(label) = self.labels.get(text, style, color, rect.width()) else {
            return;
        };
        let x = if center {
            rect.x() + (rect.width() - pixmap_width(label)) / 2
        } else {
            rect.x()
        };
        let y = rect.y() + (rect.height() - pixmap_height(label)) / 2;
        draw::blit(self.pixmap, label, x, y);
    }

    /// The width `text` takes in `style`.
    pub fn text_width(&mut self, text: &str, style: TextStyle) -> i32 {
        self.labels
            .get(text, style, self.palette.text, i32::MAX)
            .map_or(0, |label| pixmap_width(label))
    }

    /// A sidebar entry, `NAV_ITEM_HEIGHT` tall: lit when hovered, and when
    /// `selected` filled with an accent mark at its left edge. Its label
    /// starts 40 pixels in; returns the color to draw its icon in, 20
    /// pixels in.
    pub fn nav_item(&mut self, rect: Rect, text: &str, selected: bool, action: A) -> ColorU8 {
        let hovered = self.hit(rect, action);
        let palette = self.palette;
        let center_y = rect.y() + rect.height() / 2;
        if selected {
            self.fill(rect, CONTROL_RADIUS, palette.hover);
            self.fill(
                Rect::new_clamped(rect.x(), center_y - 8, 3, 16),
                1.5,
                palette.accent,
            );
        } else if hovered {
            let faint = with_alpha(palette.hover, palette.hover.alpha() * 2 / 3);
            self.fill(rect, CONTROL_RADIUS, faint);
        }
        let style = if selected { STRONG } else { BODY };
        self.label_centered(
            text,
            (rect.x() + 40, center_y),
            style,
            palette.text,
            rect.width() - 48,
        );
        if selected {
            palette.accent
        } else {
            with_alpha(palette.text, 200)
        }
    }

    /// A section heading, its capitals centered on `center_y`.
    pub fn heading(&mut self, text: &str, (x, center_y): (i32, i32), max_width: i32) {
        let color = self.palette.text;
        self.label_centered(text, (x, center_y), HEADING, color, max_width);
    }

    /// A card: a raised surface with a hairline edge.
    pub fn card(&mut self, rect: Rect) {
        let palette = self.palette;
        self.fill(rect, CARD_RADIUS, palette.card);
        self.outline(rect, CARD_RADIUS, palette.border);
    }

    /// A hairline between rows of a card.
    pub fn divider(&mut self, x: i32, y: i32, width: i32) {
        let color = self.palette.border;
        draw::fill_rect(
            self.pixmap,
            Rect::new_clamped(x, y, width, 1),
            color,
            Transform::identity(),
        );
    }

    /// A toggle switch with its top-left corner at `at`; `position` runs
    /// from 0 (off) to 1 (on), in between while it slides.
    pub fn toggle(&mut self, at: (i32, i32), position: f32, action: A) {
        let rect = Rect::new_clamped(at.0, at.1, TOGGLE_SIZE.0, TOGGLE_SIZE.1);
        self.hit(rect, action);
        let palette = self.palette;
        let off = if palette.dark {
            rgb(0x3A, 0x3A, 0x40)
        } else {
            rgb(0xE4, 0xE4, 0xE8)
        };
        let position = position.clamp(0.0, 1.0);
        let half = to_f32(TOGGLE_SIZE.1) / 2.0;
        self.fill(rect, half, mix(off, palette.accent, position));
        let knob = 9.0;
        let travel = to_f32(TOGGLE_SIZE.0) - 2.0 * (knob + 2.0);
        let center = (
            to_f32(rect.x()) + 2.0 + knob + travel * position,
            to_f32(rect.y()) + half,
        );
        let identity = Transform::identity();
        draw::fill_circle(
            self.pixmap,
            (center.0, center.1 + 1.0),
            knob + 0.5,
            ColorU8::from_rgba(0, 0, 0, 36),
            identity,
        );
        draw::fill_circle(self.pixmap, center, knob, WHITE, identity);
        if !palette.dark {
            draw::stroke_circle(self.pixmap, center, knob - 0.5, 1.0, LIGHT_EDGE, identity);
        }
    }

    /// The width a segmented control of `options` takes.
    pub fn segmented_width(&mut self, options: &[&str]) -> i32 {
        options
            .iter()
            .map(|option| self.text_width(option, STRONG) + 28)
            .sum::<i32>()
            + 4
    }

    /// A segmented control from `rect`'s left edge: one segment per option,
    /// each as wide as its label, the `selected` one raised. Clicking
    /// option `i` runs `action(i)`.
    pub fn segmented(
        &mut self,
        rect: Rect,
        options: &[&str],
        selected: usize,
        action: impl Fn(usize) -> A,
    ) {
        let palette = self.palette;
        self.fill(rect, 8.0, palette.hover);
        let mut x = rect.x() + 2;
        for (position, option) in options.iter().enumerate() {
            let width = self.text_width(option, STRONG) + 28;
            let segment = Rect::new_clamped(x, rect.y() + 2, width, rect.height() - 4);
            x += width;
            let hovered = self.hit(segment, action(position));
            let (style, color) = if position == selected {
                if palette.dark {
                    self.fill(segment, 6.0, ColorU8::from_rgba(255, 255, 255, 26));
                } else {
                    self.fill(
                        segment.translate(0, 1),
                        6.0,
                        ColorU8::from_rgba(0, 0, 0, 13),
                    );
                    self.fill(segment, 6.0, palette.card);
                    self.outline(segment, 6.0, LIGHT_EDGE);
                }
                (STRONG, palette.text)
            } else if hovered {
                (BODY, with_alpha(palette.text, 217))
            } else {
                (BODY, with_alpha(palette.text, 158))
            };
            self.label_in(option, segment, style, color, true);
        }
    }

    /// A color swatch of `radius` around `center`, ringed in its color and
    /// checked when `selected`.
    pub fn swatch(
        &mut self,
        center: (i32, i32),
        radius: i32,
        color: ColorU8,
        selected: bool,
        action: A,
    ) {
        let rect = Rect::new_clamped(
            center.0 - radius - 4,
            center.1 - radius - 4,
            2 * radius + 8,
            2 * radius + 8,
        );
        let hovered = self.hit(rect, action);
        let (x, y) = (to_f32(center.0), to_f32(center.1));
        let radius = to_f32(radius);
        let ring = match (selected, hovered) {
            (true, _) => Some(color),
            (false, true) => Some(with_alpha(self.palette.text, 38)),
            (false, false) => None,
        };
        if let Some(ring) = ring {
            draw::stroke_circle(
                self.pixmap,
                (x, y),
                radius + 4.0,
                2.0,
                ring,
                Transform::identity(),
            );
        }
        draw::fill_circle(self.pixmap, (x, y), radius, color, Transform::identity());
        if selected {
            self.check((x, y), radius * 0.95, WHITE);
        }
    }

    /// A check mark `size` pixels across around `center`.
    pub fn check(&mut self, (x, y): (f32, f32), size: f32, color: ColorU8) {
        let points = [
            (x - size * 0.42, y + size * 0.02),
            (x - size * 0.12, y + size * 0.32),
            (x + size * 0.42, y - size * 0.3),
        ];
        let [(x0, y0), (x1, y1), (x2, y2)] = points;
        let mut path = PathBuilder::new();
        path.move_to(x0, y0);
        path.line_to(x1, y1);
        path.line_to(x2, y2);
        if let Some(path) = path.finish() {
            let stroke = Stroke {
                width: (size / 6.0).clamp(1.5, 2.0),
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Stroke::default()
            };
            self.pixmap.stroke_path(
                &path,
                &draw::solid(color),
                &stroke,
                Transform::identity(),
                None,
            );
        }
    }

    /// The width a button labelled `text` takes.
    pub fn button_width(&mut self, text: &str) -> i32 {
        self.text_width(text, STRONG) + 32
    }

    /// A raised button filling `rect`.
    pub fn button(&mut self, rect: Rect, text: &str, action: A) {
        let hovered = self.hit(rect, action);
        let palette = self.palette;
        self.fill(rect.translate(0, 1), CONTROL_RADIUS, RAISED_EDGE);
        self.fill(rect, CONTROL_RADIUS, palette.card);
        if hovered {
            self.fill(rect, CONTROL_RADIUS, palette.hover);
        }
        self.outline(rect, CONTROL_RADIUS, palette.border);
        self.label_in(text, rect, STRONG, palette.text, true);
    }

    /// A small rounded badge from `x`, centered on `center_y` and tinted
    /// with `color`; returns its width.
    pub fn pill(&mut self, text: &str, (x, center_y): (i32, i32), color: ColorU8) -> i32 {
        let width = self.text_width(text, BADGE) + 16;
        let rect = Rect::new_clamped(x, center_y - 10, width, 20);
        self.fill(rect, 10.0, with_alpha(color, 36));
        self.label_in(text, rect, BADGE, color, true);
        width
    }

    /// A thin scrollbar along `area`'s right edge, when `content` is
    /// taller than `area` and scrolled down by `scroll`.
    pub fn scrollbar(&mut self, area: Rect, scroll: i32, content: i32) {
        let max = content - area.height();
        if max <= 0 {
            return;
        }
        let track = area.height() - 12;
        let thumb = (track * area.height() / content).max(24);
        let y = area.y() + 6 + (track - thumb) * scroll.clamp(0, max) / max;
        let bar = Rect::new_clamped(area.right() - 6, y, 3, thumb);
        let color = with_alpha(self.palette.text, 64);
        self.fill(bar, 1.5, color);
    }
}
