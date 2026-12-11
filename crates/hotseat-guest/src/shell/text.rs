//! Single-line labels: shaped and rasterized with `swash` from a font
//! file, or drawn from a built-in 5 by 7 bitmap font when no font file is
//! on disk, so a bare image still shows legible titles.

use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use swash::scale::{Render, ScaleContext, Source};
use swash::shape::ShapeContext;
use swash::zeno::{Format, Vector};
use swash::{CacheKey, FontRef, GlyphId};
use tiny_skia::{ColorU8, Pixmap};

use super::{to_f32, to_i32, to_u8};

/// Fonts tried in order when the theme names none: variable Inter, whose
/// weight axis sets every label's weight, then static Inter (Debian's
/// `fonts-inter`, which the Seat image ships) with its other weights
/// beside it ([`STATIC_WEIGHTS`]), then common sans fonts of Linux and
/// macOS.
const SYSTEM_FONTS: &[&str] = &[
    "/usr/share/fonts/truetype/inter/InterVariable.ttf",
    "/usr/share/fonts/opentype/inter/InterVariable.ttf",
    "/usr/share/fonts/opentype/inter/Inter-Regular.otf",
    "/usr/share/fonts/truetype/inter/Inter-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/System/Library/Fonts/SFNS.ttf",
    "/System/Library/Fonts/Helvetica.ttc",
];

/// Monospaced fonts tried in order for text and code: Debian's
/// `fonts-noto-mono`, which the Seat image ships, then those of the
/// machines tests and previews run on.
const MONOSPACE_FONTS: &[&str] = &[
    "/usr/share/fonts/truetype/noto/NotoSansMono-Regular.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    "/System/Library/Fonts/SFNSMono.ttf",
    "/System/Library/Fonts/Menlo.ttc",
];

/// The faces of a static family looked for beside its `-Regular` file, by
/// the suffix that replaces `Regular` in its name, with their weights.
const STATIC_WEIGHTS: &[(&str, u16)] = &[
    ("Regular", 400),
    ("Medium", 500),
    ("SemiBold", 600),
    ("Bold", 700),
];

/// Labels this size or smaller have their outlines hinted to the pixel
/// grid, which keeps their horizontal strokes crisp at 1x.
const HINTED_MAX_SIZE: f32 = 16.0;

/// The only folders a theme's font is read from, by path or by name.
const FONT_DIRS: &[&str] = &["/usr/share/fonts", "/usr/local/share/fonts"];

/// How deep the name lookup walks [`FONT_DIRS`].
const FONT_DIR_DEPTH: usize = 4;

/// Font files larger than this are refused: a label font is a few MiB.
const MAX_FONT_BYTES: u64 = 32 * 1024 * 1024;

/// The file extensions of font files.
const FONT_EXTENSIONS: &[&str] = &["ttf", "otf", "ttc"];

/// The font files read, by path, while any renderer of the process uses
/// them: the compositor's shell, its menus and its screenshots, or an
/// app's windows, share one copy of a font rather than read one each.
static FONT_FILES: Mutex<Vec<(PathBuf, Weak<[u8]>)>> = Mutex::new(Vec::new());

/// The largest label size in pixels; a label is one line of a bar.
const MAX_FONT_SIZE: f32 = 256.0;

/// The longest label in bytes. Window titles come from apps: longer ones
/// are cut, since no bar shows more.
pub const MAX_LABEL_BYTES: usize = 256;

/// The ellipsis that ends a truncated label.
const ELLIPSIS: &str = "\u{2026}";

/// The gamma applied to a glyph's coverage, for light text and dark text.
/// Coverage blended in sRGB thins strokes: light text on dark the most,
/// so it is lifted more, and dark text on light only slightly, as font
/// smoothing does, never so much that it smears.
const LIGHT_TEXT_GAMMA: f32 = 0.90;
const DARK_TEXT_GAMMA: f32 = 0.92;

/// How a label is set: its size in pixels, its weight (400 regular, 500
/// medium, 600 semibold, 700 bold) and whether its figures are all one width, so a
/// clock or a column of numbers doesn't jitter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextStyle {
    /// The size in pixels.
    pub size: f32,
    /// The weight, on the OpenType `wght` scale.
    pub weight: u16,
    /// Whether figures are tabular (`tnum`).
    pub tabular: bool,
}

impl TextStyle {
    /// Proportional figures at `size` and `weight`.
    #[must_use]
    pub const fn new(size: f32, weight: u16) -> Self {
        Self {
            size,
            weight,
            tabular: false,
        }
    }

    /// The same style with tabular figures.
    #[must_use]
    pub const fn tabular(self) -> Self {
        Self {
            tabular: true,
            ..self
        }
    }

    /// The weight axis setting for the shaper and scaler.
    fn variations(self) -> [(&'static str, f32); 1] {
        [("wght", f32::from(self.weight))]
    }

    /// The feature settings for the shaper.
    fn features(self) -> &'static [(&'static str, u16)] {
        if self.tabular { &[("tnum", 1)] } else { &[] }
    }

    /// Letter spacing in pixels: none for body sizes, tightened toward
    /// -0.4 px at 20 px and up, where default spacing looks loose.
    fn tracking(self) -> f32 {
        -0.4 * ((self.size - 14.0) / 6.0).clamp(0.0, 1.0)
    }
}

/// Rasterizes single-line labels into premultiplied RGBA pixmaps.
pub struct TextRenderer {
    /// One variable face, or a family's static faces from light to heavy;
    /// none for the bitmap font.
    faces: Vec<LoadedFont>,
    shape: ShapeContext,
    scale: ScaleContext,
}

impl fmt::Debug for TextRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextRenderer")
            .field("outline_faces", &self.faces.len())
            .finish_non_exhaustive()
    }
}

struct LoadedFont {
    /// The font file, shared with every renderer using it.
    data: Arc<[u8]>,
    offset: u32,
    key: CacheKey,
    /// Whether the font has a weight axis, which sets every weight.
    variable: bool,
    /// A static face's weight; a heavier label is emboldened from it.
    weight: u16,
}

impl LoadedFont {
    fn parse(data: Arc<[u8]>, weight: u16) -> Option<Self> {
        let font = FontRef::from_index(&data, 0)?;
        let variable = font
            .variations()
            .any(|axis| axis.tag() == swash::tag_from_bytes(b"wght"));
        let (offset, key) = (font.offset, font.key);
        Some(Self {
            data,
            offset,
            key,
            variable,
            weight,
        })
    }

    fn as_ref(&self) -> FontRef<'_> {
        FontRef {
            data: &self.data,
            offset: self.offset,
            key: self.key,
        }
    }
}

impl TextRenderer {
    /// A renderer using `font` (a path to a font file in the system font
    /// folders, or a name looked up in them), else the first system sans font found, else
    /// the bitmap font.
    #[must_use]
    pub fn new(font: Option<&str>) -> Self {
        let faces = font
            .and_then(resolve_font)
            .into_iter()
            .chain(SYSTEM_FONTS.iter().map(PathBuf::from))
            .find_map(|path| load_family(&path))
            .unwrap_or_default();
        Self::with_faces(faces)
    }

    /// A renderer using the first monospaced system font found, else
    /// [`TextRenderer::new`]'s default font.
    #[must_use]
    pub fn monospace() -> Self {
        MONOSPACE_FONTS
            .iter()
            .find_map(|path| load_family(Path::new(path)))
            .map_or_else(|| Self::new(None), Self::with_faces)
    }

    /// A renderer using only the built-in bitmap font.
    #[must_use]
    pub fn bitmap() -> Self {
        Self::with_faces(Vec::new())
    }

    /// A renderer using the OpenType or TrueType font in `data`, or `None`
    /// when it isn't one.
    #[must_use]
    pub fn from_font_bytes(data: Vec<u8>) -> Option<Self> {
        LoadedFont::parse(data.into(), 400).map(|font| Self::with_faces(vec![font]))
    }

    fn with_faces(faces: Vec<LoadedFont>) -> Self {
        Self {
            faces,
            shape: ShapeContext::new(),
            scale: ScaleContext::new(),
        }
    }

    /// The horizontal pen position, in pixels, of byte offset `bytes` within
    /// `text` when `text` is shaped as one run in `style` (so kerning across
    /// `bytes` matches the rendered label).
    #[must_use]
    pub fn cursor_x(&mut self, text: &str, bytes: usize, style: TextStyle) -> i32 {
        let text = clip_label(text);
        let bytes = text.floor_char_boundary(bytes.min(text.len()));
        if bytes == 0 || !(style.size > 0.0 && style.size <= MAX_FONT_SIZE) {
            return 0;
        }
        if let Some(loaded) = face(&self.faces, style.weight) {
            let mut pen = 0.0;
            for (start, _, advance) in
                clusters_of(&mut self.shape, loaded.as_ref(), text, style, 1.0)
            {
                if usize::try_from(start).unwrap_or(usize::MAX) >= bytes {
                    break;
                }
                pen += advance;
            }
            to_i32(pen.round())
        } else {
            let scale = to_i32((style.size / 8.0).round()).max(1);
            let count = text.get(..bytes).map_or(0, |prefix| prefix.chars().count());
            i32::try_from(count)
                .unwrap_or(i32::MAX)
                .saturating_mul(BITMAP_ADVANCE * scale)
        }
    }

    /// The width, in screen pixels, a label of all of `text` in `style`
    /// takes, as [`Self::rasterize`] draws it at one pixel to each.
    #[must_use]
    pub fn label_width(&mut self, text: &str, style: TextStyle) -> i32 {
        self.rasterize(text, style, ColorU8::from_rgba(0, 0, 0, 255), i32::MAX, 1)
            .map_or(0, |label| i32::try_from(label.width()).unwrap_or(i32::MAX))
    }

    /// `text` set in `style` in `color`, cut with an ellipsis to fit
    /// `max_width`, drawn `scale` pixels to each of the style's pixels:
    /// `style` and `max_width` are in screen pixels, the pixmap in buffer
    /// pixels. The pixmap is one line tall, with capital letters centered
    /// in it and the baseline at the same place for every label of that
    /// size: a label centered in a row looks centered, and labels in the
    /// same bar line up. Only the first [`MAX_LABEL_BYTES`] of `text` are
    /// drawn. `None` when nothing fits, `text` is empty or the size isn't
    /// a label size.
    pub fn rasterize(
        &mut self,
        text: &str,
        style: TextStyle,
        color: ColorU8,
        max_width: i32,
        scale: i32,
    ) -> Option<Pixmap> {
        let text = clip_label(text);
        let size = style.size;
        if text.is_empty() || max_width <= 0 || !(size > 0.0 && size <= MAX_FONT_SIZE) {
            return None;
        }
        let scale = scale.max(1);
        let line = match face(&self.faces, style.weight) {
            Some(font) => outline_line(
                font,
                (&mut self.shape, &mut self.scale),
                text,
                style,
                max_width,
                to_f32(scale),
            ),
            None => bitmap_line(text, size, max_width, scale),
        }?;
        line.into_pixmap(color)
    }
}

/// The face of `faces` that sets `weight`: the nearest, a heavier one on
/// a tie, so it is emboldened only past the heaviest.
fn face(faces: &[LoadedFont], weight: u16) -> Option<&LoadedFont> {
    faces
        .iter()
        .min_by_key(|face| (face.weight.abs_diff(weight), face.weight < weight))
}

/// `text` cut to at most [`MAX_LABEL_BYTES`], on a character boundary.
#[must_use]
pub fn clip_label(text: &str) -> &str {
    text.get(..text.floor_char_boundary(MAX_LABEL_BYTES))
        .unwrap_or_default()
}

/// A line's coverage, one byte per pixel.
struct Coverage {
    width: usize,
    height: usize,
    alpha: Vec<u8>,
}

impl Coverage {
    fn new(width: i32, height: i32) -> Option<Self> {
        let width = usize::try_from(width).ok().filter(|&width| width > 0)?;
        let height = usize::try_from(height).ok().filter(|&height| height > 0)?;
        Some(Self {
            width,
            height,
            alpha: vec![0; width.checked_mul(height)?],
        })
    }

    fn add(&mut self, x: i32, y: i32, value: u8) {
        let (Ok(x), Ok(y)) = (usize::try_from(x), usize::try_from(y)) else {
            return;
        };
        if x >= self.width || y >= self.height {
            return;
        }
        // Where glyphs overlap, their coverage adds as one shape over
        // another does (source over), so a seam between them stays smooth.
        if let Some(slot) = self.alpha.get_mut(y * self.width + x) {
            let (old, new) = (u16::from(*slot), u16::from(value));
            *slot = u8::try_from(old + new - (old * new + 127) / 255).unwrap_or(u8::MAX);
        }
    }

    fn into_pixmap(self, color: ColorU8) -> Option<Pixmap> {
        let mut pixmap = Pixmap::new(
            u32::try_from(self.width).ok()?,
            u32::try_from(self.height).ok()?,
        )?;
        // Rec. 601 luma, from 0 to 1.
        let luma = (0.299 * f32::from(color.red())
            + 0.587 * f32::from(color.green())
            + 0.114 * f32::from(color.blue()))
            / 255.0;
        let gamma = if luma > 0.5 {
            LIGHT_TEXT_GAMMA
        } else {
            DARK_TEXT_GAMMA
        };
        let ramp: [u8; 256] = std::array::from_fn(|coverage| {
            let coverage = u8::try_from(coverage).map_or(1.0, |c| f32::from(c) / 255.0);
            to_u8(coverage.powf(gamma) * 255.0)
        });
        for (pixel, &coverage) in pixmap.pixels_mut().iter_mut().zip(&self.alpha) {
            let coverage = ramp[usize::from(coverage)];
            let alpha = u16::from(color.alpha()) * u16::from(coverage) / 255;
            let alpha = u8::try_from(alpha).unwrap_or(u8::MAX);
            *pixel =
                ColorU8::from_rgba(color.red(), color.green(), color.blue(), alpha).premultiply();
        }
        Some(pixmap)
    }
}

struct Placed {
    id: GlyphId,
    x: f32,
}

/// `text`'s line in `loaded`, set at `style`'s size times `ratio`, the
/// buffer pixels to each of its pixels, within `max_width` screen pixels.
fn outline_line(
    loaded: &LoadedFont,
    (shape, scale): (&mut ShapeContext, &mut ScaleContext),
    text: &str,
    style: TextStyle,
    max_width: i32,
    ratio: f32,
) -> Option<Coverage> {
    let font = loaded.as_ref();
    let size = style.size * ratio;
    let max_width = to_f32(max_width) * ratio;
    let clusters = clusters_of(shape, font, text, style, ratio);
    let ellipsis = (clusters.iter().map(|(_, _, advance)| advance).sum::<f32>() > max_width)
        .then(|| clusters_of(shape, font, ELLIPSIS, style, ratio));
    let ellipsis_width: f32 = ellipsis
        .iter()
        .flatten()
        .map(|(_, _, advance)| advance)
        .sum();

    let mut glyphs = Vec::new();
    let mut pen = 0.0;
    for (_, cluster, advance) in clusters {
        if ellipsis.is_some() && pen + advance + ellipsis_width > max_width {
            break;
        }
        glyphs.extend(cluster.into_iter().map(|glyph| Placed {
            id: glyph.id,
            x: pen + glyph.x,
        }));
        pen += advance;
    }
    if let Some(ellipsis) = ellipsis {
        if pen + ellipsis_width > max_width {
            return None;
        }
        for (_, cluster, advance) in ellipsis {
            glyphs.extend(cluster.into_iter().map(|glyph| Placed {
                id: glyph.id,
                x: pen + glyph.x,
            }));
            pen += advance;
        }
    }

    // Capital letters sit centered in the line: the baseline is as far
    // below the cap height's middle as the line's top is above it, so a
    // label centered in a row is optically centered. Descenders and
    // ascenders keep their room. Small sizes are hinted, so horizontal
    // strokes land on whole pixels and stay crisp; larger ones are drawn
    // as designed. The baseline is always on a whole pixel.
    let mut scaler = scale
        .builder(font)
        .size(size)
        .hint(size <= HINTED_MAX_SIZE)
        .variations(style.variations())
        .build();
    let metrics = font.metrics(&[]).scale(size);
    let ascent = to_i32(metrics.ascent.ceil());
    let descent = to_i32(metrics.descent.abs().ceil());
    // Older TrueType fonts without an OS/2 v2 cap-height field (such as
    // DejaVu Sans) report 0 here; measure 'H' directly when absent.
    let cap_height = if metrics.cap_height > 0.0 {
        metrics.cap_height
    } else {
        let h_id = font.charmap().map('H');
        let measured = (h_id != 0)
            .then(|| scaler.scale_outline(h_id))
            .flatten()
            .map(|outline| outline.bounds().max.y);
        measured
            .filter(|&height| height > 0.0)
            .unwrap_or(metrics.ascent * 0.7)
    };
    let cap = to_i32(cap_height.round()).max(1);
    let baseline = ascent.max(descent + cap);
    let height = 2 * baseline - cap;
    let mut line = Coverage::new(to_i32(pen.ceil()).saturating_add(1), height)?;
    let mut render = Render::new(&[Source::Outline]);
    render.format(Format::Alpha);
    // A static face is emboldened only for a weight heavier than any face
    // loaded.
    if !loaded.variable && style.weight > loaded.weight {
        render.embolden(f32::from(style.weight - loaded.weight) / 400.0);
    }
    for glyph in glyphs {
        let origin = glyph.x.floor();
        render.offset(Vector::new(glyph.x - origin, 0.0));
        let Some(image) = render.render(&mut scaler, glyph.id) else {
            continue;
        };
        let Ok(image_width @ 1..) = usize::try_from(image.placement.width) else {
            continue;
        };
        let left = to_i32(origin) + image.placement.left;
        let top = baseline - image.placement.top;
        for (row, values) in (0..).zip(image.data.chunks_exact(image_width)) {
            for (column, &value) in (0..).zip(values) {
                line.add(left + column, top + row, value);
            }
        }
    }
    Some(line)
}

/// Shapes `text` into clusters, each with its starting byte offset in `text`,
/// its glyphs (positioned from the cluster's origin) and its advance, at
/// `style`'s size times `ratio`. Its tracking is the style's, scaled the
/// same: a label is spaced alike at every scale.
fn clusters_of(
    shape: &mut ShapeContext,
    font: FontRef<'_>,
    text: &str,
    style: TextStyle,
    ratio: f32,
) -> Vec<(u32, Vec<Placed>, f32)> {
    let tracking = style.tracking() * ratio;
    let mut shaper = shape
        .builder(font)
        .size(style.size * ratio)
        .variations(style.variations())
        .features(style.features())
        .build();
    shaper.add_str(text);
    let mut clusters = Vec::new();
    shaper.shape_with(|cluster| {
        let start = cluster.source.start;
        let mut pen = 0.0;
        let glyphs = cluster
            .glyphs
            .iter()
            .map(|glyph| {
                let placed = Placed {
                    id: glyph.id,
                    x: pen + glyph.x,
                };
                pen += glyph.advance;
                placed
            })
            .collect();
        // Tracking spaces out what advances; it never pulls a mark or other
        // zero-width cluster back, nor turns an advance negative.
        let advance = cluster.advance();
        let advance = if advance > 0.0 {
            (advance + tracking).max(0.0)
        } else {
            advance
        };
        clusters.push((start, glyphs, advance));
    });
    clusters
}

/// Columns and rows of a bitmap glyph, and its advance in font pixels.
const BITMAP_COLUMNS: i32 = 5;
const BITMAP_ROWS: i32 = 7;
const BITMAP_ADVANCE: i32 = 6;

/// `text`'s line in the bitmap font at `size`, within `max_width` screen
/// pixels, drawn `ratio` buffer pixels to each screen pixel.
fn bitmap_line(text: &str, size: f32, max_width: i32, ratio: i32) -> Option<Coverage> {
    // Whole-pixel scaling keeps every stroke crisp: 13 px labels draw
    // each font pixel as 2 by 2, and as 4 by 4 at 2x.
    let scale = to_i32((size / 8.0).round()).max(1) * ratio;
    let advance = BITMAP_ADVANCE * scale;
    let max_width = max_width.saturating_mul(ratio);
    let mut chars: Vec<char> = text.chars().collect();
    let fits = |count: usize| {
        i32::try_from(count).map_or(i32::MAX, |count| count.saturating_mul(advance)) <= max_width
    };
    if !fits(chars.len()) {
        // Three dots stand in for the ellipsis, which isn't ASCII.
        while !chars.is_empty() && !fits(chars.len() + 3) {
            chars.pop();
        }
        if !fits(chars.len() + 3) {
            return None;
        }
        chars.extend(['.'; 3]);
    }
    let count = i32::try_from(chars.len()).ok()?;
    let mut line = Coverage::new(count.checked_mul(advance)?, (BITMAP_ROWS + 2) * scale)?;
    for (index, ch) in (0..).zip(chars) {
        let columns = bitmap_glyph(ch);
        for (column, bits) in (0..BITMAP_COLUMNS).zip(columns) {
            for row in (0..BITMAP_ROWS).filter(|row| bits & (1 << row) != 0) {
                for dy in 0..scale {
                    for dx in 0..scale {
                        line.add(
                            index * advance + column * scale + dx,
                            (row + 1) * scale + dy,
                            u8::MAX,
                        );
                    }
                }
            }
        }
    }
    Some(line)
}

/// The columns of `ch`, top row in bit 0; `?` for anything outside
/// printable ASCII.
fn bitmap_glyph(ch: char) -> [u8; 5] {
    let index = u32::from(ch)
        .checked_sub(0x20)
        .and_then(|index| usize::try_from(index).ok())
        .filter(|&index| index < FONT_5X7.len())
        .unwrap_or(usize::from(b'?' - 0x20));
    FONT_5X7.get(index).copied().unwrap_or_default()
}

/// Printable ASCII (`0x20..=0x7E`), five columns per glyph.
#[rustfmt::skip]
const FONT_5X7: [[u8; 5]; 95] = [
    [0x00, 0x00, 0x00, 0x00, 0x00], [0x00, 0x00, 0x5F, 0x00, 0x00], [0x00, 0x07, 0x00, 0x07, 0x00],
    [0x14, 0x7F, 0x14, 0x7F, 0x14], [0x24, 0x2A, 0x7F, 0x2A, 0x12], [0x23, 0x13, 0x08, 0x64, 0x62],
    [0x36, 0x49, 0x55, 0x22, 0x50], [0x00, 0x05, 0x03, 0x00, 0x00], [0x00, 0x1C, 0x22, 0x41, 0x00],
    [0x00, 0x41, 0x22, 0x1C, 0x00], [0x14, 0x08, 0x3E, 0x08, 0x14], [0x08, 0x08, 0x3E, 0x08, 0x08],
    [0x00, 0x50, 0x30, 0x00, 0x00], [0x08, 0x08, 0x08, 0x08, 0x08], [0x00, 0x60, 0x60, 0x00, 0x00],
    [0x20, 0x10, 0x08, 0x04, 0x02], [0x3E, 0x51, 0x49, 0x45, 0x3E], [0x00, 0x42, 0x7F, 0x40, 0x00],
    [0x42, 0x61, 0x51, 0x49, 0x46], [0x21, 0x41, 0x45, 0x4B, 0x31], [0x18, 0x14, 0x12, 0x7F, 0x10],
    [0x27, 0x45, 0x45, 0x45, 0x39], [0x3C, 0x4A, 0x49, 0x49, 0x30], [0x01, 0x71, 0x09, 0x05, 0x03],
    [0x36, 0x49, 0x49, 0x49, 0x36], [0x06, 0x49, 0x49, 0x29, 0x1E], [0x00, 0x36, 0x36, 0x00, 0x00],
    [0x00, 0x56, 0x36, 0x00, 0x00], [0x08, 0x14, 0x22, 0x41, 0x00], [0x14, 0x14, 0x14, 0x14, 0x14],
    [0x00, 0x41, 0x22, 0x14, 0x08], [0x02, 0x01, 0x51, 0x09, 0x06], [0x32, 0x49, 0x79, 0x41, 0x3E],
    [0x7E, 0x11, 0x11, 0x11, 0x7E], [0x7F, 0x49, 0x49, 0x49, 0x36], [0x3E, 0x41, 0x41, 0x41, 0x22],
    [0x7F, 0x41, 0x41, 0x22, 0x1C], [0x7F, 0x49, 0x49, 0x49, 0x41], [0x7F, 0x09, 0x09, 0x09, 0x01],
    [0x3E, 0x41, 0x49, 0x49, 0x7A], [0x7F, 0x08, 0x08, 0x08, 0x7F], [0x00, 0x41, 0x7F, 0x41, 0x00],
    [0x20, 0x40, 0x41, 0x3F, 0x01], [0x7F, 0x08, 0x14, 0x22, 0x41], [0x7F, 0x40, 0x40, 0x40, 0x40],
    [0x7F, 0x02, 0x0C, 0x02, 0x7F], [0x7F, 0x04, 0x08, 0x10, 0x7F], [0x3E, 0x41, 0x41, 0x41, 0x3E],
    [0x7F, 0x09, 0x09, 0x09, 0x06], [0x3E, 0x41, 0x51, 0x21, 0x5E], [0x7F, 0x09, 0x19, 0x29, 0x46],
    [0x46, 0x49, 0x49, 0x49, 0x31], [0x01, 0x01, 0x7F, 0x01, 0x01], [0x3F, 0x40, 0x40, 0x40, 0x3F],
    [0x1F, 0x20, 0x40, 0x20, 0x1F], [0x3F, 0x40, 0x38, 0x40, 0x3F], [0x63, 0x14, 0x08, 0x14, 0x63],
    [0x07, 0x08, 0x70, 0x08, 0x07], [0x61, 0x51, 0x49, 0x45, 0x43], [0x00, 0x7F, 0x41, 0x41, 0x00],
    [0x02, 0x04, 0x08, 0x10, 0x20], [0x00, 0x41, 0x41, 0x7F, 0x00], [0x04, 0x02, 0x01, 0x02, 0x04],
    [0x40, 0x40, 0x40, 0x40, 0x40], [0x00, 0x01, 0x02, 0x04, 0x00], [0x20, 0x54, 0x54, 0x54, 0x78],
    [0x7F, 0x48, 0x44, 0x44, 0x38], [0x38, 0x44, 0x44, 0x44, 0x20], [0x38, 0x44, 0x44, 0x48, 0x7F],
    [0x38, 0x54, 0x54, 0x54, 0x18], [0x08, 0x7E, 0x09, 0x01, 0x02], [0x0C, 0x52, 0x52, 0x52, 0x3E],
    [0x7F, 0x08, 0x04, 0x04, 0x78], [0x00, 0x44, 0x7D, 0x40, 0x00], [0x20, 0x40, 0x44, 0x3D, 0x00],
    [0x7F, 0x10, 0x28, 0x44, 0x00], [0x00, 0x41, 0x7F, 0x40, 0x00], [0x7C, 0x04, 0x18, 0x04, 0x78],
    [0x7C, 0x08, 0x04, 0x04, 0x78], [0x38, 0x44, 0x44, 0x44, 0x38], [0x7C, 0x14, 0x14, 0x14, 0x08],
    [0x08, 0x14, 0x14, 0x18, 0x7C], [0x7C, 0x08, 0x04, 0x04, 0x08], [0x48, 0x54, 0x54, 0x54, 0x20],
    [0x04, 0x3F, 0x44, 0x40, 0x20], [0x3C, 0x40, 0x40, 0x20, 0x7C], [0x1C, 0x20, 0x40, 0x20, 0x1C],
    [0x3C, 0x40, 0x30, 0x40, 0x3C], [0x44, 0x28, 0x10, 0x28, 0x44], [0x0C, 0x50, 0x50, 0x50, 0x3C],
    [0x44, 0x64, 0x54, 0x4C, 0x44], [0x00, 0x08, 0x36, 0x41, 0x00], [0x00, 0x00, 0x7F, 0x00, 0x00],
    [0x00, 0x41, 0x36, 0x08, 0x00], [0x08, 0x04, 0x08, 0x10, 0x08],
];

/// The font at `path` and, when it is a static `-Regular` face, the other
/// weights of [`STATIC_WEIGHTS`] found beside it, from light to heavy.
/// A sibling must be a file in the same folder, through every link.
fn load_family(path: &Path) -> Option<Vec<LoadedFont>> {
    let primary = LoadedFont::parse(shared_font(path)?, 400)?;
    let stem = path.file_stem().and_then(|stem| stem.to_str());
    let base = stem.and_then(|stem| stem.strip_suffix("-Regular"));
    let (Some(base), false) = (base, primary.variable) else {
        return Some(vec![primary]);
    };
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    let folder = fs::canonicalize(path).ok()?.parent()?.to_path_buf();
    let mut faces = vec![primary];
    for &(suffix, weight) in STATIC_WEIGHTS.iter().filter(|(_, weight)| *weight != 400) {
        let sibling = path.with_file_name(format!("{base}-{suffix}.{extension}"));
        let beside =
            fs::canonicalize(&sibling).is_ok_and(|real| real.parent() == Some(folder.as_path()));
        if let Some(face) = beside
            .then(|| shared_font(&sibling))
            .flatten()
            .and_then(|data| LoadedFont::parse(data, weight))
        {
            faces.push(face);
        }
    }
    Some(faces)
}

/// A theme's `font`: a path, or a file name (without extension) looked up
/// in the system font folders. Either way it must resolve, through every
/// link and `..`, to a font file inside [`FONT_DIRS`]: the theme comes
/// from the Seat's creator, and PID 1 reads nothing else for it.
fn resolve_font(font: &str) -> Option<PathBuf> {
    let path = if font.contains('/') {
        PathBuf::from(font)
    } else {
        FONT_DIRS
            .iter()
            .find_map(|dir| find_font(Path::new(dir), font, FONT_DIR_DEPTH))?
    };
    let path = fs::canonicalize(path).ok()?;
    let inside = FONT_DIRS
        .iter()
        .filter_map(|dir| fs::canonicalize(dir).ok())
        .any(|dir| path.starts_with(dir));
    (inside && has_font_extension(&path)).then_some(path)
}

fn has_font_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            FONT_EXTENSIONS
                .iter()
                .any(|font| ext.eq_ignore_ascii_case(font))
        })
}

fn find_font(dir: &Path, name: &str, depth: usize) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        // The entry itself, not where a link points: linked folders are
        // never walked.
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            subdirs.push(path);
            continue;
        }
        let stem_matches = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem.eq_ignore_ascii_case(name));
        if stem_matches && has_font_extension(&path) {
            return Some(path);
        }
    }
    let depth = depth.checked_sub(1)?;
    subdirs
        .into_iter()
        .find_map(|subdir| find_font(&subdir, name, depth))
}

/// The font file at `path`, read once while any renderer of the process
/// holds it ([`FONT_FILES`]), as [`read_font`] reads it.
fn shared_font(path: &Path) -> Option<Arc<[u8]>> {
    let mut files = FONT_FILES.lock().unwrap_or_else(PoisonError::into_inner);
    files.retain(|(_, data)| data.strong_count() > 0);
    if let Some(data) = files
        .iter()
        .find(|(read, _)| read == path)
        .and_then(|(_, data)| data.upgrade())
    {
        return Some(data);
    }
    let data: Arc<[u8]> = read_font(path)?.into();
    files.push((path.to_path_buf(), Arc::downgrade(&data)));
    Some(data)
}

/// A regular file of at most [`MAX_FONT_BYTES`]. Devices, pipes, sockets
/// and pseudo-files are refused before they are opened (opening a pipe
/// blocks) and again once open, and reading stops past the limit whatever
/// the file claims its size is.
fn read_font(path: &Path) -> Option<Vec<u8>> {
    let regular = |metadata: fs::Metadata| metadata.is_file() && metadata.len() <= MAX_FONT_BYTES;
    if !regular(fs::metadata(path).ok()?) {
        return None;
    }
    let file = File::open(path).ok()?;
    if !regular(file.metadata().ok()?) {
        return None;
    }
    let mut data = Vec::new();
    file.take(MAX_FONT_BYTES + 1).read_to_end(&mut data).ok()?;
    (u64::try_from(data.len()).ok()? <= MAX_FONT_BYTES).then_some(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    const INK: ColorU8 = ColorU8::from_rgba(0, 0, 0, 255);
    const BODY: TextStyle = TextStyle::new(13.0, 400);

    fn inked_columns(pixmap: &Pixmap) -> usize {
        let width = usize::try_from(pixmap.width()).expect("width");
        (0..width)
            .filter(|&x| {
                pixmap
                    .pixels()
                    .iter()
                    .skip(x)
                    .step_by(width)
                    .any(|pixel| pixel.alpha() > 0)
            })
            .count()
    }

    #[test]
    fn the_bitmap_font_draws_legible_labels_and_truncates() {
        let mut text = TextRenderer::bitmap();
        let label = text.rasterize("Inbox", BODY, INK, 400, 1).expect("label");
        // 5 glyphs at 2x scale, 12 px apart.
        assert_eq!((label.width(), label.height()), (60, 18));
        assert!(inked_columns(&label) > 20);

        let cut = text
            .rasterize("A very long window title", BODY, INK, 100, 1)
            .expect("label");
        assert!(cut.width() <= 100);
        assert!(text.rasterize("Inbox", BODY, INK, 10, 1).is_none());
        assert!(text.rasterize("", BODY, INK, 100, 1).is_none());
    }

    /// At 2x a label has twice the pixels each way, cut at twice the
    /// width, so it lays out as at 1x.
    #[test]
    fn a_2x_label_has_twice_the_pixels_of_a_1x_one() {
        for mut text in [TextRenderer::bitmap(), TextRenderer::new(None)] {
            let once = text.rasterize("Inbox", BODY, INK, 400, 1).expect("1x");
            let twice = text.rasterize("Inbox", BODY, INK, 400, 2).expect("2x");
            assert!(
                twice.width().abs_diff(2 * once.width()) <= 2,
                "{} vs {}",
                twice.width(),
                once.width()
            );
            assert!(
                twice.height().abs_diff(2 * once.height()) <= 2,
                "{} vs {}",
                twice.height(),
                once.height()
            );
            let long = "A very long window title";
            let cut = text.rasterize(long, BODY, INK, 100, 2).expect("cut");
            assert!(cut.width() <= 200, "{}", cut.width());
        }
    }

    #[test]
    fn labels_are_bounded_in_length_and_size() {
        let mut text = TextRenderer::bitmap();
        let long = "\u{e9}".repeat(1000);
        assert_eq!(clip_label(&long).len(), MAX_LABEL_BYTES);
        // Never inside a character.
        assert_eq!(clip_label(&format!("a{long}")).len(), MAX_LABEL_BYTES - 1);
        let label = text
            .rasterize(&long, BODY, INK, i32::MAX, 1)
            .expect("label");
        // 128 glyphs at 2x scale, 12 px apart.
        assert_eq!(label.width(), 128 * 12);
        for size in [f32::NAN, f32::INFINITY, -1.0, 0.0, 1e9] {
            assert!(
                text.rasterize("Inbox", TextStyle::new(size, 400), INK, 400, 1)
                    .is_none(),
                "{size}"
            );
        }
    }

    #[test]
    fn a_theme_font_is_read_only_from_the_system_font_folders() {
        for font in [
            "/dev/zero",
            "/etc/passwd",
            "/usr/share/fonts/../../../etc/passwd",
            "/System/Library/Fonts/Helvetica.ttc",
        ] {
            assert_eq!(resolve_font(font), None, "{font}");
        }
        assert_eq!(read_font(Path::new("/dev/zero")), None);
        assert_eq!(read_font(Path::new("/")), None);
        // Refused, the theme falls back to a system font.
        let mut text = TextRenderer::new(Some("/dev/zero"));
        assert!(text.rasterize("Inbox", BODY, INK, 400, 1).is_some());
    }

    #[test]
    fn a_static_family_loads_its_real_weights_and_picks_the_nearest() {
        // Any static system font stands in for a family's faces.
        let Some(data) = SYSTEM_FONTS
            .iter()
            .filter_map(|path| read_font(Path::new(path)))
            .find(|data| {
                LoadedFont::parse(data.clone().into(), 400).is_some_and(|font| !font.variable)
            })
        else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("hotseat-text-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("dir");
        for name in ["Face-Regular.ttf", "Face-SemiBold.ttf", "Face-Bold.ttf"] {
            fs::write(dir.join(name), &data).expect("write");
        }
        let faces = load_family(&dir.join("Face-Regular.ttf")).expect("family");
        fs::remove_dir_all(&dir).expect("clean up");
        let weights: Vec<u16> = faces.iter().map(|face| face.weight).collect();
        assert_eq!(weights, [400, 600, 700], "Medium is missing, the rest load");
        let picked = |weight| face(&faces, weight).map(|face| face.weight);
        assert_eq!(picked(400), Some(400));
        // Medium falls to the nearer SemiBold, never emboldened Regular.
        assert_eq!(picked(500), Some(600));
        assert_eq!(picked(650), Some(700));
        assert_eq!(picked(900), Some(700));
        assert_eq!(picked(300), Some(400));
    }

    #[test]
    fn renderers_share_one_copy_of_a_font_file_while_they_hold_it() {
        let Some(path) = SYSTEM_FONTS
            .iter()
            .map(Path::new)
            .find(|path| load_family(path).is_some())
        else {
            return;
        };
        let first = load_family(path).expect("family");
        let second = load_family(path).expect("family");
        assert!(Arc::ptr_eq(&first[0].data, &second[0].data));
        drop((first, second));
        // Let go once no renderer holds it, and read again when needed.
        let again = load_family(path).expect("family");
        let files = FONT_FILES.lock().expect("fonts");
        let held = files
            .iter()
            .filter(|(read, data)| read == path && data.strong_count() > 0);
        assert_eq!(held.count(), 1);
        drop(again);
    }

    #[test]
    fn a_system_font_when_present_draws_within_the_width() {
        let mut text = TextRenderer::new(None);
        let long = "Quarterly report - final draft (2) - Browser";
        let label = text.rasterize(long, BODY, INK, 120, 1).expect("label");
        assert!(label.width() <= 121);
        assert!(inked_columns(&label) > 0);

        // Capitals sit in the middle of the line, at every weight.
        for weight in [400, 600] {
            let style = TextStyle::new(22.0, weight).tabular();
            let label = text.rasterize("HEH 10", style, INK, 400, 1).expect("label");
            let width = usize::try_from(label.width()).expect("width");
            let inked: Vec<usize> = label
                .pixels()
                .chunks_exact(width)
                .enumerate()
                .filter(|(_, row)| row.iter().any(|pixel| pixel.alpha() > 128))
                .map(|(y, _)| y)
                .collect();
            let (top, bottom) = (inked[0], inked[inked.len() - 1]);
            let height = usize::try_from(label.height()).expect("height");
            assert!(
                top.abs_diff(height - 1 - bottom) <= 1,
                "{weight}: {top}..{bottom} of {height}"
            );
        }
    }
}
