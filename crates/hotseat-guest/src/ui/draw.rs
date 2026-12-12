//! `tiny-skia` drawing primitives shared by the desktop shell and the
//! built-in apps, in whole-pixel [`Rect`]s shifted by a transform.

use std::collections::HashMap;
use std::sync::Arc;

use tiny_skia::{
    BlendMode, Color, ColorU8, FillRule, FilterQuality, GradientStop, LinearGradient, Paint, Path,
    PathBuilder, Pattern, Pixmap, PixmapPaint, Point, Shader, SpreadMode, Stroke, Transform,
};

use super::icons::IconCache;
use crate::damage::Rect;
use crate::shell::{TextRenderer, TextStyle, to_f32, to_u8};

/// Cubic control-point distance that approximates a quarter circle.
const ARC: f32 = 0.552_284_8;
/// Labels cached before the cache starts over.
const MAX_CACHED_LABELS: usize = 256;

/// The type scale every part of the OS sets its labels in.
/// A page's title.
pub const PAGE_TITLE: TextStyle = TextStyle::new(20.0, 600);
/// A name presented large, such as the About page's.
pub const HERO: TextStyle = TextStyle::new(17.0, 600);
/// Section headings and window titles.
pub const HEADING: TextStyle = TextStyle::new(13.0, 600);
/// Buttons, the selected entry and the active segment.
pub const STRONG: TextStyle = TextStyle::new(13.0, 500);
/// Body text.
pub const BODY: TextStyle = TextStyle::new(13.0, 400);
/// Secondary text and taskbar pills.
pub const CAPTION: TextStyle = TextStyle::new(12.5, 400);
/// The active taskbar pill, window titles and the clock.
pub const CAPTION_STRONG: TextStyle = TextStyle::new(12.5, 500);
/// Badges.
pub const BADGE: TextStyle = TextStyle::new(11.0, 600);

/// An opaque color.
#[must_use]
pub const fn rgb(r: u8, g: u8, b: u8) -> ColorU8 {
    ColorU8::from_rgba(r, g, b, 255)
}

/// `color` with `alpha` instead of its own.
#[must_use]
pub const fn with_alpha(color: ColorU8, alpha: u8) -> ColorU8 {
    ColorU8::from_rgba(color.red(), color.green(), color.blue(), alpha)
}

/// `from` moved `amount` (0 to 1) of the way to `to`, opaque.
#[must_use]
pub fn mix(from: ColorU8, to: ColorU8, amount: f32) -> ColorU8 {
    let channel = |a: u8, b: u8| to_u8(f32::from(a) + (f32::from(b) - f32::from(a)) * amount);
    rgb(
        channel(from.red(), to.red()),
        channel(from.green(), to.green()),
        channel(from.blue(), to.blue()),
    )
}

/// A paint of one color.
#[must_use]
pub fn solid(color: ColorU8) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color_rgba8(color.red(), color.green(), color.blue(), color.alpha());
    paint
}

/// `rect` with corner radii `[top-left, top-right, bottom-right,
/// bottom-left]`, shrunk by `inset` on every side. Radii too large for
/// the rectangle shrink together, as CSS's `border-radius` does, so only
/// the bottom corners of a strip as tall as their radius stay round.
#[must_use]
pub fn rounded_rect_path(rect: Rect, radii: [f32; 4], inset: f32) -> Option<Path> {
    rounded_path(
        (to_f32(rect.x()) + inset, to_f32(rect.y()) + inset),
        (to_f32(rect.right()) - inset, to_f32(rect.bottom()) - inset),
        radii.map(|radius| (radius - inset).max(0.0)),
    )
}

/// The rectangle from `(left, top)` to `(right, bottom)` with corner
/// radii `[top-left, top-right, bottom-right, bottom-left]`, shrunk
/// together when too large, in fractional coordinates.
#[must_use]
pub fn rounded_path(
    (left, top): (f32, f32),
    (right, bottom): (f32, f32),
    radii: [f32; 4],
) -> Option<Path> {
    let [tl, tr, br, bl] = radii.map(|radius| radius.max(0.0));
    let (width, height) = ((right - left).max(0.0), (bottom - top).max(0.0));
    let fit = [
        (width, tl + tr),
        (width, bl + br),
        (height, tl + bl),
        (height, tr + br),
    ]
    .into_iter()
    .filter(|&(_, sum)| sum > 0.0)
    .fold(1.0_f32, |fit, (side, sum)| fit.min(side / sum));
    let [tl, tr, br, bl] = [tl, tr, br, bl].map(|radius| radius * fit);
    let mut path = PathBuilder::new();
    path.move_to(left + tl, top);
    path.line_to(right - tr, top);
    path.cubic_to(
        right - tr + tr * ARC,
        top,
        right,
        top + tr - tr * ARC,
        right,
        top + tr,
    );
    path.line_to(right, bottom - br);
    path.cubic_to(
        right,
        bottom - br + br * ARC,
        right - br + br * ARC,
        bottom,
        right - br,
        bottom,
    );
    path.line_to(left + bl, bottom);
    path.cubic_to(
        left + bl - bl * ARC,
        bottom,
        left,
        bottom - bl + bl * ARC,
        left,
        bottom - bl,
    );
    path.line_to(left, top + tl);
    path.cubic_to(
        left,
        top + tl - tl * ARC,
        left + tl - tl * ARC,
        top,
        left + tl,
        top,
    );
    path.close();
    path.finish()
}

/// Fills `path` with `color`.
pub fn fill_path(pixmap: &mut Pixmap, path: &Path, color: ColorU8, transform: Transform) {
    pixmap.fill_path(path, &solid(color), FillRule::Winding, transform, None);
}

/// Strokes `path` `width` pixels wide with `color`.
pub fn stroke_path(
    pixmap: &mut Pixmap,
    path: &Path,
    width: f32,
    color: ColorU8,
    transform: Transform,
) {
    let stroke = Stroke {
        width,
        ..Stroke::default()
    };
    pixmap.stroke_path(path, &solid(color), &stroke, transform, None);
}

/// Fills `rect` with rounded corners.
pub fn fill_rounded(
    pixmap: &mut Pixmap,
    rect: Rect,
    radii: [f32; 4],
    color: ColorU8,
    transform: Transform,
) {
    if let Some(path) = rounded_rect_path(rect, radii, 0.0) {
        fill_path(pixmap, &path, color, transform);
    }
}

/// A `width` pixel line just inside `rect`'s rounded edge.
pub fn stroke_rounded(
    pixmap: &mut Pixmap,
    rect: Rect,
    radii: [f32; 4],
    width: f32,
    color: ColorU8,
    transform: Transform,
) {
    if let Some(path) = rounded_rect_path(rect, radii, width / 2.0) {
        stroke_path(pixmap, &path, width, color, transform);
    }
}

/// How far a focused text field's soft halo reaches past its edge, and
/// how strongly it shows the accent.
pub const FOCUS_HALO: i32 = 3;
const FOCUS_HALO_ALPHA: u8 = 36;

/// A focused text field's frame, the one look every search and rename box
/// shares: `fill` with a 2 pixel `accent` ring just inside its edge, and a
/// soft halo of the accent [`FOCUS_HALO`] pixels past it, its corners
/// concentric with the field's `radius`.
pub fn focused_field(
    pixmap: &mut Pixmap,
    rect: Rect,
    radius: f32,
    (fill, accent): (ColorU8, ColorU8),
    transform: Transform,
) {
    let halo = to_f32(FOCUS_HALO);
    stroke_rounded(
        pixmap,
        rect.outset(FOCUS_HALO),
        [radius + halo; 4],
        halo,
        with_alpha(accent, FOCUS_HALO_ALPHA),
        transform,
    );
    fill_rounded(pixmap, rect, [radius; 4], fill, transform);
    stroke_rounded(pixmap, rect, [radius; 4], 2.0, accent, transform);
}

/// Fills `rect`.
pub fn fill_rect(pixmap: &mut Pixmap, rect: Rect, color: ColorU8, transform: Transform) {
    fill_rounded(pixmap, rect, [0.0; 4], color, transform);
}

/// Fills a circle of `radius` around `center`.
pub fn fill_circle(
    pixmap: &mut Pixmap,
    center: (f32, f32),
    radius: f32,
    color: ColorU8,
    transform: Transform,
) {
    if let Some(path) = PathBuilder::from_circle(center.0, center.1, radius) {
        fill_path(pixmap, &path, color, transform);
    }
}

/// Strokes a circle of `radius` around `center`, `width` pixels wide.
pub fn stroke_circle(
    pixmap: &mut Pixmap,
    center: (f32, f32),
    radius: f32,
    width: f32,
    color: ColorU8,
    transform: Transform,
) {
    if let Some(path) = PathBuilder::from_circle(center.0, center.1, radius) {
        stroke_path(pixmap, &path, width, color, transform);
    }
}

/// A straight line `width` pixels wide.
pub fn line(
    pixmap: &mut Pixmap,
    points: [(f32, f32); 2],
    width: f32,
    color: ColorU8,
    transform: Transform,
) {
    let [from, to] = points;
    let mut path = PathBuilder::new();
    path.move_to(from.0, from.1);
    path.line_to(to.0, to.1);
    if let Some(path) = path.finish() {
        stroke_path(pixmap, &path, width, color, transform);
    }
}

/// Draws `image` over `pixmap` with its top-left corner at `x`, `y`.
pub fn blit(pixmap: &mut Pixmap, image: &Pixmap, x: i32, y: i32) {
    pixmap.draw_pixmap(
        x,
        y,
        image.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
}

/// Draws `image` over `pixmap` as [`blit`] does, at `opacity`.
pub fn blit_faded(pixmap: &mut Pixmap, image: &Pixmap, (x, y): (i32, i32), opacity: f32) {
    let paint = PixmapPaint {
        opacity,
        ..PixmapPaint::default()
    };
    pixmap.draw_pixmap(x, y, image.as_ref(), &paint, Transform::identity(), None);
}

/// Draws `image`, whose pixels are at `transform`'s scale, with its
/// top-left corner at `origin`, clipped to `rect` with corner `radii`.
pub fn image_rounded(
    pixmap: &mut Pixmap,
    image: &Pixmap,
    origin: (i32, i32),
    rect: Rect,
    radii: [f32; 4],
    transform: Transform,
) {
    let Some(path) = rounded_rect_path(rect, radii, 0.0) else {
        return;
    };
    let paint = Paint {
        shader: Pattern::new(
            image.as_ref(),
            SpreadMode::Pad,
            FilterQuality::Nearest,
            1.0,
            Transform::from_row(
                1.0 / transform.sx.max(1.0),
                0.0,
                0.0,
                1.0 / transform.sy.max(1.0),
                to_f32(origin.0),
                to_f32(origin.1),
            ),
        ),
        anti_alias: true,
        ..Paint::default()
    };
    pixmap.fill_path(&path, &paint, FillRule::Winding, transform, None);
}

/// A vertical gradient from `top` at `from_y` to `bottom` at `to_y`.
#[must_use]
pub fn vertical_gradient(
    from_y: f32,
    to_y: f32,
    top: ColorU8,
    bottom: ColorU8,
) -> Option<Shader<'static>> {
    vertical_ramp(from_y, to_y, &[(0.0, top), (1.0, bottom)])
}

/// A vertical gradient from `from_y` to `to_y` through `stops`, each a
/// position from 0 to 1 and its color.
#[must_use]
pub fn vertical_ramp(from_y: f32, to_y: f32, stops: &[(f32, ColorU8)]) -> Option<Shader<'static>> {
    let color = |c: ColorU8| Color::from_rgba8(c.red(), c.green(), c.blue(), c.alpha());
    LinearGradient::new(
        Point::from_xy(0.0, from_y),
        Point::from_xy(0.0, to_y),
        stops
            .iter()
            .map(|&(at, stop)| GradientStop::new(at, color(stop)))
            .collect(),
        SpreadMode::Pad,
        Transform::identity(),
    )
}

/// Fills or strokes `path` with `shader`: filled when `stroke` is `None`.
pub fn paint_path(
    pixmap: &mut Pixmap,
    path: &Path,
    shader: Shader<'static>,
    stroke: Option<f32>,
    transform: Transform,
) {
    let paint = Paint {
        shader,
        anti_alias: true,
        ..Paint::default()
    };
    match stroke {
        Some(width) => {
            let stroke = Stroke {
                width,
                ..Stroke::default()
            };
            pixmap.stroke_path(path, &paint, &stroke, transform, None);
        }
        None => pixmap.fill_path(path, &paint, FillRule::Winding, transform, None),
    }
}

/// White.
pub const WHITE: ColorU8 = rgb(0xFF, 0xFF, 0xFF);

/// Replaces `pixmap` with `image`'s pixels, its top-left corner at `x`, `y`.
pub fn copy(pixmap: &mut Pixmap, image: &Pixmap, x: i32, y: i32) {
    let paint = PixmapPaint {
        blend_mode: BlendMode::Source,
        ..PixmapPaint::default()
    };
    pixmap.draw_pixmap(x, y, image.as_ref(), &paint, Transform::identity(), None);
}

/// Copies `rect` of `from` into the same place in `to`, an image of the
/// same width, row by row; what of it either lacks is left out.
pub fn copy_rect(from: &Pixmap, to: &mut Pixmap, rect: Rect) {
    let (Ok(stride), Ok(x), Ok(y), Ok(width), Ok(rows)) = (
        usize::try_from(from.width()),
        usize::try_from(rect.x()),
        usize::try_from(rect.y()),
        usize::try_from(rect.width()),
        usize::try_from(rect.height()),
    ) else {
        return;
    };
    if from.width() != to.width() || x.checked_add(width).is_none_or(|end| end > stride) {
        return;
    }
    for row in y..y + rows {
        let start = (row * stride + x) * 4;
        let range = start..start + width * 4;
        if let (Some(source), Some(target)) =
            (from.data().get(range.clone()), to.data_mut().get_mut(range))
        {
            target.copy_from_slice(source);
        }
    }
}

/// Copies into `rect` of `to` the pixels of `from` there, `from` having
/// its top-left corner at `origin` on `to`; what of `rect` either lacks is
/// left as it is.
pub fn copy_from(from: &Pixmap, origin: (i32, i32), to: &mut Pixmap, rect: Rect) {
    let Some(rect) = Rect::new(origin.0, origin.1, pixmap_width(from), pixmap_height(from))
        .and_then(|drawn| drawn.intersect(rect))
        .and_then(|drawn| drawn.intersect(Rect::new(0, 0, pixmap_width(to), pixmap_height(to))?))
    else {
        return;
    };
    let index = |value: i32| usize::try_from(value).unwrap_or(0);
    let (from_stride, to_stride) = (index(pixmap_width(from)), index(pixmap_width(to)));
    let (width, x) = (index(rect.width()), index(rect.x()));
    let left = index(rect.x() - origin.0);
    for row in rect.y()..rect.bottom() {
        let source = (index(row - origin.1) * from_stride + left) * 4;
        let target = (index(row) * to_stride + x) * 4;
        if let (Some(source), Some(target)) = (
            from.data().get(source..source + width * 4),
            to.data_mut().get_mut(target..target + width * 4),
        ) {
            target.copy_from_slice(source);
        }
    }
}

/// Makes `rect` of `pixmap` transparent; what of it the pixmap lacks is
/// left out.
pub fn clear_rect(pixmap: &mut Pixmap, rect: Rect) {
    let Some(rect) = Rect::new(0, 0, pixmap_width(pixmap), pixmap_height(pixmap))
        .and_then(|all| all.intersect(rect))
    else {
        return;
    };
    let (Ok(stride), Ok(x), Ok(y), Ok(width), Ok(rows)) = (
        usize::try_from(pixmap.width()),
        usize::try_from(rect.x()),
        usize::try_from(rect.y()),
        usize::try_from(rect.width()),
        usize::try_from(rect.height()),
    ) else {
        return;
    };
    for row in pixmap
        .data_mut()
        .chunks_exact_mut(stride * 4)
        .skip(y)
        .take(rows)
    {
        if let Some(pixels) = row.get_mut(x * 4..(x + width) * 4) {
            pixels.fill(0);
        }
    }
}

/// `text` in `style` in at most two lines of `room` pixels: the first
/// broken after the last space that fits, or else between characters; the
/// second is the rest, which drawing cuts with an ellipsis. Desktop icons
/// and the Start menu's tiles name their apps and files so, and the
/// Package Installer wraps a package's description so.
pub fn wrap_lines<'a>(
    labels: &mut LabelCache,
    text: &'a str,
    style: TextStyle,
    room: i32,
) -> (&'a str, Option<&'a str>) {
    let width = |labels: &mut LabelCache, bytes: usize| labels.cursor_x(text, bytes, style);
    if width(labels, text.len()) <= room {
        return (text, None);
    }
    // The longest start that fits, by halving: the pen only moves on.
    let ends: Vec<usize> = text.char_indices().map(|(at, _)| at).skip(1).collect();
    let (mut low, mut high) = (0, ends.len());
    while low < high {
        let middle = (low + high).div_ceil(2);
        if width(labels, ends[middle - 1]) <= room {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    let Some(&fits) = low.checked_sub(1).and_then(|index| ends.get(index)) else {
        return (text, None);
    };
    if text[fits..].starts_with(' ') {
        return (&text[..fits], Some(text[fits..].trim_start()));
    }
    match text[..fits].rfind(' ').filter(|&space| space > 0) {
        Some(space) => (&text[..space], Some(text[space + 1..].trim_start())),
        None => (&text[..fits], Some(&text[fits..])),
    }
}

/// Asserts that `twice`, a frame drawn at 2x, halved, shows `once`, the
/// same frame at 1x: hairlines and edges anti-alias a little differently,
/// in under a 500th of the pixels; a label drawn even 3 pixels out of place
/// differs in several times as many.
#[cfg(test)]
pub(crate) fn assert_2x_shows_1x(twice: &Pixmap, once: &Pixmap) {
    let halved = resample(twice, once.width(), once.height(), FilterQuality::Bilinear);
    let halved = halved.expect("halved");
    let apart = halved
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .zip(once.data().as_chunks::<4>().0)
        .filter(|(a, b)| a.iter().zip(b.iter()).any(|(a, b)| a.abs_diff(*b) > 48))
        .count();
    let pixels = usize::try_from(once.width() * once.height()).expect("pixels");
    assert!(
        apart <= pixels / 500,
        "{apart} pixels of a 2x frame are far from 1x"
    );
}

/// `image` stretched or squeezed to `width` by `height`, filtered with
/// `quality`; at least one pixel each way.
#[must_use]
pub fn resample(image: &Pixmap, width: u32, height: u32, quality: FilterQuality) -> Option<Pixmap> {
    let mut scaled = Pixmap::new(width.max(1), height.max(1))?;
    let side = |pixels: u32| to_f32(i32::try_from(pixels).unwrap_or(i32::MAX).max(1));
    let paint = PixmapPaint {
        quality,
        ..PixmapPaint::default()
    };
    let transform = Transform::from_scale(
        side(scaled.width()) / side(image.width()),
        side(scaled.height()) / side(image.height()),
    );
    scaled.draw_pixmap(0, 0, image.as_ref(), &paint, transform, None);
    Some(scaled)
}

/// The width of `pixmap` in pixels.
#[must_use]
pub fn pixmap_width(pixmap: &Pixmap) -> i32 {
    i32::try_from(pixmap.width()).unwrap_or(0)
}

/// The height of `pixmap` in pixels.
#[must_use]
pub fn pixmap_height(pixmap: &Pixmap) -> i32 {
    i32::try_from(pixmap.height()).unwrap_or(0)
}

/// A rasterized label: its pixels at the cache's scale, and its size in
/// screen pixels for layout.
#[derive(Debug, Clone)]
pub struct Label {
    pixmap: Arc<Pixmap>,
    scale: i32,
}

impl Label {
    /// The label's pixels, `scale` to each screen pixel.
    #[must_use]
    pub fn pixmap(&self) -> &Pixmap {
        &self.pixmap
    }

    /// Its width in screen pixels.
    #[must_use]
    pub fn width(&self) -> i32 {
        pixmap_width(&self.pixmap).saturating_add(self.scale - 1) / self.scale
    }

    /// Its height in screen pixels.
    #[must_use]
    pub fn height(&self) -> i32 {
        pixmap_height(&self.pixmap).saturating_add(self.scale - 1) / self.scale
    }

    /// The middle of its ink, the box of its pixels at least half as
    /// opaque as its most, in its own pixels from its top-left corner:
    /// where a shape behind it centers on what the eye sees, whatever its
    /// glyphs' side bearings and its line's room for descenders. `None`
    /// when it shows nothing.
    #[must_use]
    pub fn ink_center(&self) -> Option<(f32, f32)> {
        let width = pixmap_width(&self.pixmap).max(1);
        let pixels = self.pixmap.pixels();
        let most = pixels
            .iter()
            .map(|pixel| pixel.alpha())
            .max()
            .filter(|&a| a > 0)?;
        let (mut left, mut top, mut right, mut bottom) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        for (index, pixel) in (0..).zip(pixels) {
            if u16::from(pixel.alpha()) * 2 >= u16::from(most) {
                let (x, y) = (index % width, index / width);
                (left, top) = (left.min(x), top.min(y));
                (right, bottom) = (right.max(x), bottom.max(y));
            }
        }
        Some((
            to_f32(left + right + 1) / 2.0,
            to_f32(top + bottom + 1) / 2.0,
        ))
    }

    /// Draws it over `pixmap`, whose pixels are at the label's scale, with
    /// its top-left corner at screen point `x`, `y`.
    pub fn draw(&self, pixmap: &mut Pixmap, x: i32, y: i32) {
        blit(
            pixmap,
            &self.pixmap,
            x.saturating_mul(self.scale),
            y.saturating_mul(self.scale),
        );
    }

    /// Draws it from screen point `x`, its capital letters centered on
    /// `center_y`, as its line box centers them.
    pub fn draw_centered(&self, pixmap: &mut Pixmap, x: i32, center_y: i32) {
        blit(
            pixmap,
            &self.pixmap,
            x.saturating_mul(self.scale),
            center_y.saturating_mul(self.scale) - pixmap_height(&self.pixmap) / 2,
        );
    }
}

/// Rasterized labels, kept so redraws copy pixels instead of shaping text.
#[derive(Debug)]
pub struct LabelCache {
    text: TextRenderer,
    /// The buffer pixels labels are drawn to each screen pixel.
    scale: i32,
    /// Labels by their text, then by how they are drawn: looked up by the
    /// borrowed text, so a hit copies neither the text nor the pixels.
    cache: HashMap<String, HashMap<LabelStyle, Label>>,
    /// How many labels `cache` holds.
    cached: usize,
    /// App icons painted at this scale, with this font's initials.
    icons: IconCache,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct LabelStyle {
    size: u32,
    weight: u16,
    tabular: bool,
    color: [u8; 4],
    max_width: i32,
}

impl LabelCache {
    /// A cache drawing labels with `text`, at 1x.
    #[must_use]
    pub fn new(text: TextRenderer) -> Self {
        Self {
            text,
            scale: 1,
            cache: HashMap::new(),
            cached: 0,
            icons: IconCache::default(),
        }
    }

    /// Draws labels with `text` from now on.
    pub fn set_renderer(&mut self, text: TextRenderer) {
        self.text = text;
        self.clear();
    }

    /// Draws labels `scale` buffer pixels to each screen pixel from now
    /// on, forgetting those drawn at another scale.
    pub fn set_scale(&mut self, scale: i32) {
        let scale = scale.max(1);
        if scale != self.scale {
            self.scale = scale;
            self.clear();
        }
    }

    /// The buffer pixels labels are drawn to each screen pixel.
    #[must_use]
    pub const fn scale(&self) -> i32 {
        self.scale
    }

    /// `text` set in `text_style` in `color`, cut to `max_width` screen
    /// pixels; `None` when nothing fits.
    pub fn get(
        &mut self,
        text: &str,
        text_style: TextStyle,
        color: ColorU8,
        max_width: i32,
    ) -> Option<&Label> {
        let style = LabelStyle {
            size: text_style.size.to_bits(),
            weight: text_style.weight,
            tabular: text_style.tabular,
            color: [color.red(), color.green(), color.blue(), color.alpha()],
            max_width,
        };
        let hit = self
            .cache
            .get(text)
            .is_some_and(|styles| styles.contains_key(&style));
        if !hit {
            if self.cached >= MAX_CACHED_LABELS {
                self.cache.clear();
                self.cached = 0;
            }
            let pixmap = self
                .text
                .rasterize(text, text_style, color, max_width, self.scale)?;
            let label = Label {
                pixmap: Arc::new(pixmap),
                scale: self.scale,
            };
            if let Some(styles) = self.cache.get_mut(text) {
                styles.insert(style, label);
            } else {
                self.cache
                    .insert(text.to_owned(), HashMap::from([(style, label)]));
            }
            self.cached += 1;
        }
        self.cache.get(text)?.get(&style)
    }

    /// The horizontal pen position, in screen pixels, of byte offset
    /// `bytes` in `text`.
    pub fn cursor_x(&mut self, text: &str, bytes: usize, style: TextStyle) -> i32 {
        self.text.cursor_x(text, bytes, style)
    }

    /// The app icons painted at this scale and with this font.
    pub fn icons(&mut self) -> &mut IconCache {
        &mut self.icons
    }

    /// Forgets every label, and every icon.
    pub fn clear(&mut self) {
        self.cache.clear();
        self.cached = 0;
        self.icons.clear();
    }
}
