//! The controls the built-in apps are made of, drawn immediate-mode: each
//! frame draws every control and records where it can be clicked, and the
//! next click is matched against those rectangles.

use tiny_skia::{ColorU8, LineCap, LineJoin, PathBuilder, Pixmap, Stroke, Transform};

use super::draw::{
    self, BADGE, BODY, CAPTION, HEADING, LabelCache, PAGE_TITLE, STRONG, WHITE, mix, pixmap_height,
    pixmap_width, rgb, with_alpha,
};
use super::icons::{self, Glyph};
use super::tokens::{
    CARD_INSET, CARD_RADIUS, CONTROL_RADIUS, PILL_RADIUS, ROW_HEIGHT, SEGMENT_INSET,
    SEGMENT_THUMB_RADIUS, TALL_ROW_HEIGHT,
};
use crate::damage::Rect;
use crate::shell::{Palette, TextStyle, to_f32};

/// A toggle switch's size.
pub const TOGGLE_SIZE: (i32, i32) = (38, 22);
/// A sidebar entry's height, and the gap between entries.
pub const NAV_ITEM_HEIGHT: i32 = 32;
const NAV_ITEM_GAP: i32 = 2;
/// The widest a page's cards grow.
pub const MAX_CONTENT: i32 = 680;
/// A read-only row's height.
pub const INFO_ROW: i32 = 40;
/// A page title's line, and the gap under it.
const PAGE_TITLE_LINE: i32 = 28;
pub const PAGE_TITLE_GAP: i32 = 16;
/// A section heading's gap above it, its line, and the gap under it.
pub const SECTION_GAP: i32 = 20;
const SECTION_LINE: i32 = 16;
const SECTION_BELOW: i32 = 8;
/// A segment's leading glyph and the gap after it, and the padding at a
/// segment's start with a glyph and without, and at its end.
const SEGMENT_GLYPH: i32 = 14;
const SEGMENT_GLYPH_GAP: i32 = 6;
const SEGMENT_START: i32 = 10;
const SEGMENT_PADDING: i32 = 12;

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
        let radius = to_f32(PILL_RADIUS);
        if selected {
            self.fill(rect, radius, palette.hover);
            self.fill(
                Rect::new_clamped(rect.x(), center_y - 8, 3, 16),
                1.5,
                palette.accent,
            );
        } else if hovered {
            let faint = with_alpha(palette.hover, palette.hover.alpha() * 2 / 3);
            self.fill(rect, radius, faint);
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

    /// The sidebar's entries from the top of a sidebar `width` wide, each
    /// with its glyph: the `selected` one filled, and clicking one runs its
    /// action.
    pub fn sidebar(&mut self, width: i32, items: &[(Glyph, &str, A)], selected: usize) {
        let mut y = 8;
        for (index, &(glyph, text, action)) in items.iter().enumerate() {
            let rect = Rect::new_clamped(8, y, width - 16, NAV_ITEM_HEIGHT);
            let color = self.nav_item(rect, text, index == selected, action);
            let center = (rect.x() + 20, rect.y() + NAV_ITEM_HEIGHT / 2);
            icons::glyph(self.pixmap, glyph, center, color);
            y += NAV_ITEM_HEIGHT + NAV_ITEM_GAP;
        }
    }

    /// A page's title on a line from `top`; returns where that line ends.
    pub fn page_title(&mut self, text: &str, left: i32, top: i32, width: i32) -> i32 {
        let color = self.palette.text;
        let center_y = top + PAGE_TITLE_LINE / 2;
        self.label_centered(text, (left, center_y), PAGE_TITLE, color, width);
        top + PAGE_TITLE_LINE
    }

    /// A section's heading [`SECTION_GAP`] below `y`; returns where its
    /// card starts under it.
    pub fn section(&mut self, text: &str, left: i32, y: i32, width: i32) -> i32 {
        let y = y + SECTION_GAP;
        self.heading(text, (left + 4, y + SECTION_LINE / 2), width);
        y + SECTION_LINE + SECTION_BELOW
    }

    /// A card row from `at`, [`ROW_HEIGHT`] tall with only a title or
    /// [`TALL_ROW_HEIGHT`] with a description under it; returns where its
    /// control of `size` goes, on the right, vertically centered.
    pub fn row(
        &mut self,
        at: (i32, i32),
        width: i32,
        title: &str,
        description: Option<&str>,
        size: (i32, i32),
    ) -> Rect {
        let palette = self.palette;
        let (left, y) = at;
        let height = if description.is_some() {
            TALL_ROW_HEIGHT
        } else {
            ROW_HEIGHT
        };
        let control_width = size.0.min(width - 2 * CARD_INSET);
        let control = Rect::new_clamped(
            left + width - CARD_INSET - control_width,
            y + (height - size.1) / 2,
            control_width,
            size.1,
        );
        let room = control.x() - left - 2 * CARD_INSET;
        // With a description, the pair is centered: a 16 pixel title line,
        // 2 pixels, and a 15 pixel description line.
        let title_y = if description.is_some() {
            y + height / 2 - 9
        } else {
            y + height / 2
        };
        self.label_centered(
            title,
            (left + CARD_INSET, title_y),
            STRONG,
            palette.text,
            room,
        );
        if let Some(description) = description {
            let at = (left + CARD_INSET, y + height / 2 + 9);
            self.label_centered(description, at, CAPTION, palette.text_muted, room);
        }
        control
    }

    /// A card of read-only rows from `y`, each a label on the left and its
    /// value on the right; returns where it ends.
    pub fn info_card(&mut self, left: i32, y: i32, width: i32, rows: &[(&str, String)]) -> i32 {
        let palette = self.palette;
        let height = i32::try_from(rows.len()).unwrap_or(0) * INFO_ROW;
        self.card(Rect::new_clamped(left, y, width, height));
        let value_style = BODY.tabular();
        let half = (width - 2 * CARD_INSET) / 2;
        for (index, (label, value)) in (0..).zip(rows) {
            let top = y + index * INFO_ROW;
            if index > 0 {
                self.divider(left + CARD_INSET, top, width - 2 * CARD_INSET);
            }
            let center_y = top + INFO_ROW / 2;
            let at = (left + CARD_INSET, center_y);
            self.label_centered(label, at, BODY, palette.text_muted, half);
            let value_width = self
                .text_width(value, value_style)
                .min(width - 2 * CARD_INSET - half);
            let at = (left + width - CARD_INSET - value_width, center_y);
            self.label_centered(value, at, value_style, palette.text, value_width);
        }
        y + height
    }

    /// A card: a raised surface with a hairline edge.
    pub fn card(&mut self, rect: Rect) {
        let palette = self.palette;
        let radius = to_f32(CARD_RADIUS);
        self.fill(rect, radius, palette.card);
        self.outline(rect, radius, palette.border);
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

    /// The width a segmented control of `options` takes, each led by its
    /// glyph in `glyphs` when there are any.
    pub fn segmented_width(&mut self, options: &[&str], glyphs: &[Glyph]) -> i32 {
        options
            .iter()
            .enumerate()
            .map(|(index, option)| self.segment_width(option, glyphs.get(index).is_some()))
            .sum::<i32>()
            + 2 * SEGMENT_INSET
    }

    /// A segment's natural width: its glyph, label and padding.
    fn segment_width(&mut self, option: &str, glyph: bool) -> i32 {
        let lead = if glyph {
            SEGMENT_START + SEGMENT_GLYPH + SEGMENT_GLYPH_GAP
        } else {
            SEGMENT_PADDING
        };
        lead + self.text_width(option, STRONG) + SEGMENT_PADDING
    }

    /// A segmented control in `rect`, from its left edge: a track with one
    /// segment per option, each as wide as its label and led by its glyph
    /// in `glyphs` when there are any, the `selected` one a raised thumb
    /// [`SEGMENT_INSET`] inside the track. When `rect` is narrower than
    /// that, the segments shrink alike to fit it, their labels cut short.
    /// Clicking option `i` runs `action(i)`.
    pub fn segmented(
        &mut self,
        rect: Rect,
        options: &[&str],
        glyphs: &[Glyph],
        selected: usize,
        action: impl Fn(usize) -> A,
    ) {
        let palette = self.palette;
        self.fill(rect, to_f32(CONTROL_RADIUS), palette.hover);
        let widths: Vec<i32> = options
            .iter()
            .enumerate()
            .map(|(index, option)| self.segment_width(option, glyphs.get(index).is_some()))
            .collect();
        let total: i32 = widths.iter().sum();
        let room = (rect.width() - 2 * SEGMENT_INSET).max(0);
        // Each segment's edges, from the natural widths' running sum.
        let fit = |end: i32| {
            if total > room {
                end * room / total
            } else {
                end
            }
        };
        let thumb = to_f32(SEGMENT_THUMB_RADIUS);
        let mut end = 0;
        for (position, (option, width)) in options.iter().zip(widths).enumerate() {
            let left = fit(end);
            end += width;
            let Some(segment) = Rect::new(
                rect.x() + SEGMENT_INSET + left,
                rect.y() + SEGMENT_INSET,
                fit(end) - left,
                rect.height() - 2 * SEGMENT_INSET,
            ) else {
                continue;
            };
            let hovered = self.hit(segment, action(position));
            let (style, color) = if position == selected {
                if palette.dark {
                    self.fill(segment, thumb, ColorU8::from_rgba(255, 255, 255, 26));
                } else {
                    self.fill(segment.translate(0, 1), thumb, LIGHT_EDGE);
                    self.fill(segment, thumb, palette.card);
                    self.outline(segment, thumb, LIGHT_EDGE);
                }
                (STRONG, palette.text)
            } else if hovered {
                (STRONG, with_alpha(palette.text, 217))
            } else {
                (STRONG, palette.text_muted)
            };
            self.segment_content(
                segment,
                option,
                glyphs.get(position).copied(),
                (style, color),
            );
        }
    }

    /// A segment's glyph and label, centered as a group in `segment`, the
    /// label cut short to keep clear of its round ends.
    fn segment_content(
        &mut self,
        segment: Rect,
        option: &str,
        glyph: Option<Glyph>,
        (style, color): (TextStyle, ColorU8),
    ) {
        let lead = glyph.map_or(0, |_| SEGMENT_GLYPH + SEGMENT_GLYPH_GAP);
        let room = (segment.width() - 2 * CONTROL_RADIUS - lead).max(0);
        let Some(label) = self.labels.get(option, style, color, room) else {
            return;
        };
        let label_width = pixmap_width(label);
        let label_height = pixmap_height(label);
        let x = segment.x() + (segment.width() - lead - label_width) / 2;
        let center_y = segment.y() + segment.height() / 2;
        if let Some(glyph) = glyph {
            icons::glyph(self.pixmap, glyph, (x + SEGMENT_GLYPH / 2, center_y), color);
        }
        draw::blit(self.pixmap, label, x + lead, center_y - label_height / 2);
    }

    /// A color swatch of `radius` around `center`, ringed in its color
    /// when `selected`.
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
        let edge = ColorU8::from_rgba(0, 0, 0, 31);
        draw::stroke_circle(
            self.pixmap,
            (x, y),
            radius - 0.5,
            1.0,
            edge,
            Transform::identity(),
        );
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
        self.text_width(text, STRONG) + 2 * SEGMENT_PADDING
    }

    /// A raised button filling `rect`.
    pub fn button(&mut self, rect: Rect, text: &str, action: A) {
        let hovered = self.hit(rect, action);
        let palette = self.palette;
        let radius = to_f32(CONTROL_RADIUS);
        self.fill(rect.translate(0, 1), radius, RAISED_EDGE);
        self.fill(rect, radius, palette.card);
        if hovered {
            self.fill(rect, radius, palette.hover);
        }
        self.outline(rect, radius, palette.border);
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
        if track <= 0 {
            return;
        }
        let thumb = (track * area.height() / content).max(24).min(track);
        let y = area.y() + 6 + (track - thumb) * scroll.clamp(0, max) / max;
        let bar = Rect::new_clamped(area.right() - 6, y, 3, thumb);
        let color = with_alpha(self.palette.text, 64);
        self.fill(bar, 1.5, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::{ShellStyle, TextRenderer};

    #[test]
    fn a_segmented_control_stays_inside_a_narrow_rect() {
        let mut pixmap = Pixmap::new(240, 48).expect("pixmap");
        let mut labels = LabelCache::new(TextRenderer::bitmap());
        let mut hits = Vec::new();
        let window = Rect::new_clamped(0, 0, 240, 48);
        let rect = Rect::new_clamped(20, 10, 160, crate::ui::tokens::CONTROL_HEIGHT);
        let options = ["Sharp", "Subtle", "Rounded", "Soft"];
        {
            let palette = ShellStyle::default().palette;
            let mut ui = Ui::new(
                &mut pixmap,
                &mut labels,
                palette,
                (0, 0),
                window,
                Some((100, 20)),
                &mut hits,
            );
            assert!(
                ui.segmented_width(&options, &[]) > rect.width(),
                "too narrow"
            );
            ui.segmented(rect, &options, &[], 2, |index| index);
        }
        let targets: Vec<usize> = hits.iter().map(|&(_, index)| index).collect();
        assert_eq!(targets, [0, 1, 2, 3], "every option can be clicked");
        for (target, _) in &hits {
            assert!(
                target.x() >= rect.x() && target.right() <= rect.right(),
                "{target:?} is outside {rect:?}"
            );
        }
        for (index, pixel) in pixmap.pixels().iter().enumerate() {
            let (x, y) = (index % 240, index / 240);
            let (x, y) = (i32::try_from(x).expect("x"), i32::try_from(y).expect("y"));
            if !rect.contains(x, y) {
                assert_eq!(pixel.alpha(), 0, "painted outside the control at {x}, {y}");
            }
        }
    }
}
