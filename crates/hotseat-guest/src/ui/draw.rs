//! `tiny-skia` drawing primitives shared by the desktop shell and the
//! built-in apps, in whole-pixel [`Rect`]s shifted by a transform.

use std::collections::HashMap;
use std::sync::Arc;

use tiny_skia::{
    BlendMode, Color, ColorU8, FillRule, FilterQuality, GradientStop, LinearGradient, Paint, Path,
    PathBuilder, Pattern, Pixmap, PixmapPaint, Point, Shader, SpreadMode, Stroke, Transform,
};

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

/// Draws `image` with its top-left corner at `origin`, clipped to `rect`
/// with corner `radii`.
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
            Transform::from_translate(to_f32(origin.0), to_f32(origin.1)),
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

/// Rasterized labels, kept so redraws copy pixels instead of shaping text.
#[derive(Debug)]
pub struct LabelCache {
    text: TextRenderer,
    /// Labels by their text, then by how they are drawn: looked up by the
    /// borrowed text, so a hit copies neither the text nor the pixels.
    cache: HashMap<String, HashMap<LabelStyle, Arc<Pixmap>>>,
    /// How many labels `cache` holds.
    cached: usize,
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
    /// A cache drawing labels with `text`.
    #[must_use]
    pub fn new(text: TextRenderer) -> Self {
        Self {
            text,
            cache: HashMap::new(),
            cached: 0,
        }
    }

    /// Draws labels with `text` from now on.
    pub fn set_renderer(&mut self, text: TextRenderer) {
        self.text = text;
        self.clear();
    }

    /// `text` set in `text_style` in `color`, cut to `max_width`; `None`
    /// when nothing fits.
    pub fn get(
        &mut self,
        text: &str,
        text_style: TextStyle,
        color: ColorU8,
        max_width: i32,
    ) -> Option<&Arc<Pixmap>> {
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
                self.clear();
            }
            let label = Arc::new(self.text.rasterize(text, text_style, color, max_width)?);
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

    /// The horizontal pen position of byte offset `bytes` in `text`.
    pub fn cursor_x(&mut self, text: &str, bytes: usize, style: TextStyle) -> i32 {
        self.text.cursor_x(text, bytes, style)
    }

    /// Forgets every label.
    pub fn clear(&mut self) {
        self.cache.clear();
        self.cached = 0;
    }
}
