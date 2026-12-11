//! An image decoded and shown: the Image Viewer's and Quick Look's one
//! widget. Every format is decoded by pure Rust, within limits on the
//! file's size and on the picture's, so a crafted file can't exhaust a
//! Seat's memory. A picture fits its viewport, or is zoomed and panned.

use std::io::Cursor;
use std::path::Path;

use image::{ImageFormat, ImageReader, Limits};
use resvg::usvg;
use thiserror::Error;
use tiny_skia::{
    FilterQuality, IntSize, Paint, Pattern, Pixmap, PremultipliedColorU8, SpreadMode, Transform,
};

use super::draw::{self, CAPTION, rgb};
use super::read_file::read_regular;
use super::widgets::Ui;
use crate::damage::Rect;
use crate::mime;
use crate::shell::{to_f32, to_i32};
use crate::ui::window::PointerEvent;
use crate::wayland::keys::{CONTROL, KEY_0, KEY_1, KEY_EQUAL, KEY_KPMINUS, KEY_KPPLUS, KEY_MINUS};

/// The types the viewer decodes, as their files' extensions name them
/// ([`mime::mime_type_for`]), and `image/x-icon`, an icon's common alias:
/// the Image Viewer's desktop entry declares exactly these.
pub const MIME_TYPES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/gif",
    "image/bmp",
    "image/vnd.microsoft.icon",
    "image/x-icon",
    "image/x-tga",
    "image/x-portable-anymap",
    "image/x-portable-bitmap",
    "image/x-portable-graymap",
    "image/x-portable-pixmap",
    "image/x-portable-arbitrarymap",
    "image/qoi",
    "image/vnd.radiance",
    "image/vnd.ms-dds",
    "image/x-farbfeld",
    "image/svg+xml",
];
/// The largest image file read.
pub const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// The widest and tallest picture decoded...
pub const MAX_SIDE: u32 = 16_384;
/// ...its most pixels...
pub const MAX_PIXELS: u64 = 64_000_000;
/// ...and the most memory a decoder may take for it: its pixels as RGBA.
const MAX_DECODED_BYTES: u64 = MAX_PIXELS * 4;
/// The longer side an SVG is drawn at, sharp at any zoom on a screen.
const SVG_SIDE: f32 = 2048.0;
/// How deep an SVG's elements may nest: far past what drawings use, and
/// shallow enough that parsing and drawing it never run out of stack.
const MAX_SVG_DEPTH: u32 = 128;
/// The least and most a picture is zoomed, and each step's factor.
pub const MIN_ZOOM: f32 = 0.1;
pub const MAX_ZOOM: f32 = 8.0;
const ZOOM_STEP: f32 = 1.25;
/// How far one notch of `Ctrl`+scroll zooms: a wheel's notch is 48 pixels.
const SCROLL_ZOOM_PER_PIXEL: f32 = 0.004;
/// A checkerboard square behind a picture with transparency.
const CHECKER: i32 = 8;
/// The zoom from which pixels show as squares rather than smoothed.
const CRISP_ZOOM: f32 = 2.0;

/// Why a picture couldn't be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ImageError {
    /// The file couldn't be opened or read, or isn't a regular file.
    #[error("This file couldn't be read.")]
    Unreadable,
    /// The file or its picture is over the limits.
    #[error("This image is too large to show safely.")]
    TooLarge,
    /// It isn't in a format the viewer decodes.
    #[error("This kind of image can't be shown.")]
    Unsupported,
    /// It claims a format but doesn't decode as one.
    #[error("This image is damaged and can't be shown.")]
    Corrupt,
}

/// A decoded picture.
#[derive(Debug, Clone, PartialEq)]
pub struct Picture {
    /// Its pixels, premultiplied: an SVG's drawn larger than its size.
    pixmap: Pixmap,
    /// Its size in pixels, as a file's properties name it.
    size: (u32, u32),
    /// Its format, as people name it: "PNG", "JPEG", "SVG".
    format: &'static str,
    /// Whether it is drawn from shapes, sharp at any size: fitting may
    /// enlarge it.
    vector: bool,
    /// Whether every pixel is opaque, so no checkerboard shows through.
    opaque: bool,
}

impl Picture {
    /// Its size in pixels.
    #[must_use]
    pub const fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Its format's name.
    #[must_use]
    pub const fn format(&self) -> &'static str {
        self.format
    }

    /// Its pixels.
    #[must_use]
    pub const fn pixmap(&self) -> &Pixmap {
        &self.pixmap
    }

    /// Whether no pixel of it is see-through.
    #[must_use]
    pub const fn is_opaque(&self) -> bool {
        self.opaque
    }
}

/// Whether the file at `path` is a picture the viewer decodes, by its
/// type.
#[must_use]
pub fn is_image(path: &Path) -> bool {
    mime::mime_type_for(path).is_some_and(|mime| MIME_TYPES.contains(&mime.as_str()))
}

/// Reads and decodes the picture at `path`, at most [`MAX_FILE_BYTES`] of
/// a regular file reached through no link.
///
/// # Errors
///
/// When it can't be read, is over the limits, or doesn't decode.
pub fn load(path: &Path) -> Result<Picture, ImageError> {
    let read = read_regular(path, MAX_FILE_BYTES).map_err(|_| ImageError::Unreadable)?;
    if read.truncated {
        return Err(ImageError::TooLarge);
    }
    let svg = mime::mime_type_for(path).as_deref() == Some("image/svg+xml");
    if svg {
        decode_svg(&read.bytes)
    } else {
        decode(read.bytes, ImageFormat::from_path(path).ok())
    }
}

/// Decodes a raster picture from `bytes`, by its contents or else as
/// `fallback`, the format its name says (TGA has no signature). The bytes
/// are let go of once decoded, before the pixels are converted.
///
/// # Errors
///
/// When it is over the limits, of a format not decoded, or damaged.
pub fn decode(bytes: Vec<u8>, fallback: Option<ImageFormat>) -> Result<Picture, ImageError> {
    decode_within(bytes, fallback, MAX_SIDE, MAX_PIXELS)
}

/// Like [`decode`], enforcing `max_side` per dimension and `max_pixels`
/// total inside the image decoder itself so container formats (such as
/// ICO-embedded PNGs) cannot amplify memory past the caller's cap.
///
/// # Errors
///
/// When it is over the limits, of a format not decoded, or damaged.
pub(crate) fn decode_within(
    bytes: Vec<u8>,
    fallback: Option<ImageFormat>,
    max_side: u32,
    max_pixels: u64,
) -> Result<Picture, ImageError> {
    // Allow modest decoder scratch overhead on top of the RGBA image buffer
    // while strictly capping allocations below `MAX_DECODED_BYTES`.
    let max_alloc = max_pixels
        .saturating_mul(8)
        .clamp(4 * 1024 * 1024, MAX_DECODED_BYTES);
    let reader = || -> Result<ImageReader<Cursor<&[u8]>>, ImageError> {
        let mut reader = ImageReader::new(Cursor::new(bytes.as_slice()))
            .with_guessed_format()
            .map_err(|_| ImageError::Corrupt)?;
        if reader.format().is_none()
            && let Some(format) = fallback
        {
            reader.set_format(format);
        }
        let mut limits = Limits::default();
        limits.max_image_width = Some(max_side);
        limits.max_image_height = Some(max_side);
        limits.max_alloc = Some(max_alloc);
        reader.limits(limits);
        Ok(reader)
    };
    let format = reader()?
        .format()
        .and_then(format_name)
        .ok_or(ImageError::Unsupported)?;
    let (width, height) = reader()?.into_dimensions()?;
    if width > max_side || height > max_side || u64::from(width) * u64::from(height) > max_pixels {
        return Err(ImageError::TooLarge);
    }
    let decoded = reader()?.decode()?;
    drop(bytes);
    let rgba = decoded.into_rgba8();
    let (width, height) = rgba.dimensions();
    if width > max_side || height > max_side || u64::from(width) * u64::from(height) > max_pixels {
        return Err(ImageError::TooLarge);
    }
    let mut data = rgba.into_raw();
    let mut opaque = true;
    for pixel in data.as_chunks_mut::<4>().0 {
        let [r, g, b, a] = *pixel;
        opaque &= a == u8::MAX;
        let color = tiny_skia::ColorU8::from_rgba(r, g, b, a).premultiply();
        *pixel = [color.red(), color.green(), color.blue(), color.alpha()];
    }
    let pixmap = IntSize::from_wh(width, height)
        .and_then(|size| Pixmap::from_vec(data, size))
        .ok_or(ImageError::Corrupt)?;
    Ok(Picture {
        pixmap,
        size: (width, height),
        format,
        vector: false,
        opaque,
    })
}

/// Draws the SVG document in `bytes`, its longer side at [`SVG_SIDE`].
/// Only images inside the document are drawn: nothing it names is read
/// from the disk.
///
/// # Errors
///
/// When it doesn't parse, or has no size.
pub fn decode_svg(bytes: &[u8]) -> Result<Picture, ImageError> {
    let max_side = u32::try_from(to_i32(SVG_SIDE)).unwrap_or(2048);
    decode_svg_within(bytes, max_side, None)
}

/// Like [`decode_svg`], rendering the longer side directly at `max_side`
/// pixels and rejecting documents with more than `max_nodes` SVG elements
/// when given.
///
/// # Errors
///
/// When it doesn't parse, exceeds `max_nodes`, or has no size.
pub(crate) fn decode_svg_within(
    bytes: &[u8],
    max_side: u32,
    max_nodes: Option<usize>,
) -> Result<Picture, ImageError> {
    if max_side == 0 {
        return Err(ImageError::Corrupt);
    }
    let tree = parse_svg(bytes)?;
    if let Some(limit) = max_nodes
        && count_svg_nodes(tree.root(), 0, limit) > limit
    {
        return Err(ImageError::TooLarge);
    }
    let size = tree.size();
    let longest = size.width().max(size.height());
    let target = to_f32(i32::try_from(max_side).unwrap_or(2048));
    let scale = target / longest;
    if !scale.is_finite() || scale <= 0.0 {
        return Err(ImageError::Corrupt);
    }
    let pixels = |length: f32| u32::try_from(to_i32(length.ceil()).max(1)).unwrap_or(1);
    let mut pixmap = Pixmap::new(
        pixels(size.width() * scale).min(max_side),
        pixels(size.height() * scale).min(max_side),
    )
    .ok_or(ImageError::TooLarge)?;
    resvg::render(
        &tree,
        Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let opaque = pixmap.pixels().iter().all(|pixel| pixel.alpha() == u8::MAX);
    Ok(Picture {
        pixmap,
        size: (pixels(size.width()), pixels(size.height())),
        format: "SVG",
        vector: true,
        opaque,
    })
}

fn count_svg_nodes(group: &usvg::Group, mut seen: usize, limit: usize) -> usize {
    for node in group.children() {
        seen += 1;
        if let usvg::Node::Group(inner) = node {
            seen = count_svg_nodes(inner, seen, limit);
        }
        if seen > limit {
            break;
        }
    }
    seen
}

/// The SVG document in `bytes`, parsed: only images inside it are kept,
/// and nothing it names is read from the disk.
///
/// # Errors
///
/// When it doesn't parse.
pub(crate) fn parse_svg(bytes: &[u8]) -> Result<usvg::Tree, ImageError> {
    let options = usvg::Options {
        max_depth: MAX_SVG_DEPTH,
        ..usvg::Options::default()
    };
    let resolvers = usvg::Resolvers {
        image_href: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _, _| None),
            resolve_string: Box::new(|_, _, _| None),
        },
    };
    usvg::Tree::from_data(bytes, &options, &resolvers).map_err(|_| ImageError::Corrupt)
}

/// A decoder's error, as the person reads it.
impl From<image::ImageError> for ImageError {
    fn from(error: image::ImageError) -> Self {
        match error {
            image::ImageError::Limits(_) => Self::TooLarge,
            image::ImageError::Unsupported(_) => Self::Unsupported,
            _ => Self::Corrupt,
        }
    }
}

/// The name people know `format` by, for the formats decoded.
const fn format_name(format: ImageFormat) -> Option<&'static str> {
    Some(match format {
        ImageFormat::Png => "PNG",
        ImageFormat::Jpeg => "JPEG",
        ImageFormat::WebP => "WebP",
        ImageFormat::Gif => "GIF",
        ImageFormat::Bmp => "BMP",
        ImageFormat::Ico => "ICO",
        ImageFormat::Tga => "TGA",
        ImageFormat::Pnm => "PNM",
        ImageFormat::Qoi => "QOI",
        ImageFormat::Hdr => "HDR",
        ImageFormat::Dds => "DDS",
        ImageFormat::Farbfeld => "Farbfeld",
        _ => return None,
    })
}

/// How a picture is sized.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Zoom {
    /// To fit the viewport: never enlarged, unless drawn from shapes.
    Fit,
    /// At this scale, 1 for its actual size.
    Scale(f32),
}

/// A picture, or why there is none, shown in a viewport: fitted or
/// zoomed, and panned by dragging when larger than it.
#[derive(Debug)]
pub struct ImageView {
    picture: Result<Picture, ImageError>,
    zoom: Zoom,
    /// How far the picture's center sits from the viewport's.
    pan: (f32, f32),
    /// Where it was last drawn, in window coordinates.
    viewport: Rect,
    /// A drag panning it: where it began, and the pan then.
    drag: Option<((i32, i32), (f32, f32))>,
    /// Whether the pointer is over the viewport.
    hovered: bool,
    /// The picture halved again and again, for drawing it small without
    /// shimmer.
    levels: Vec<Pixmap>,
    /// The checkerboard tile at the scale and scheme it was made for.
    checker: Option<(i32, bool, Pixmap)>,
}

impl ImageView {
    /// Shows `picture`, fitted.
    #[must_use]
    pub const fn new(picture: Result<Picture, ImageError>) -> Self {
        Self {
            picture,
            zoom: Zoom::Fit,
            pan: (0.0, 0.0),
            viewport: Rect::new_clamped(0, 0, 1, 1),
            drag: None,
            hovered: false,
            levels: Vec::new(),
            checker: None,
        }
    }

    /// Shows the picture at `path` ([`load`]).
    #[must_use]
    pub fn open(path: &Path) -> Self {
        Self::new(load(path))
    }

    /// The picture, when there is one.
    #[must_use]
    pub fn picture(&self) -> Option<&Picture> {
        self.picture.as_ref().ok()
    }

    /// Why there is no picture.
    #[must_use]
    pub fn error(&self) -> Option<ImageError> {
        self.picture.as_ref().err().copied()
    }

    /// How it is sized.
    #[must_use]
    pub const fn zoom(&self) -> Zoom {
        self.zoom
    }

    /// The scale it is drawn at, in its viewport as last drawn.
    #[must_use]
    pub fn scale(&self) -> f32 {
        match self.zoom {
            Zoom::Scale(scale) => scale,
            Zoom::Fit => self.fit_scale(),
        }
    }

    /// The scale shown as a percentage: "100%".
    #[must_use]
    pub fn zoom_label(&self) -> String {
        format!("{}%", to_i32((self.scale() * 100.0).round()))
    }

    /// The scale that fits the picture in the viewport.
    fn fit_scale(&self) -> f32 {
        let Some(picture) = self.picture() else {
            return 1.0;
        };
        let (width, height) = picture.size;
        let fit = (to_f32(self.viewport.width()) / to_f32(side(width)))
            .min(to_f32(self.viewport.height()) / to_f32(side(height)));
        if picture.vector { fit } else { fit.min(1.0) }
    }

    /// Fits it to the viewport.
    pub fn fit(&mut self) {
        self.zoom = Zoom::Fit;
        self.pan = (0.0, 0.0);
    }

    /// Shows it at its actual size.
    pub fn actual_size(&mut self) {
        self.zoom_to(1.0, None);
    }

    /// Zooms in one step.
    pub fn zoom_in(&mut self) {
        self.zoom_to(self.scale() * ZOOM_STEP, None);
    }

    /// Zooms out one step.
    pub fn zoom_out(&mut self) {
        self.zoom_to(self.scale() / ZOOM_STEP, None);
    }

    /// Zooms to `scale`, kept within [`MIN_ZOOM`]..[`MAX_ZOOM`], keeping
    /// the point of the picture under `about` (window coordinates), or
    /// else at the viewport's center, where it is.
    pub fn zoom_to(&mut self, scale: f32, about: Option<(i32, i32)>) {
        if self.picture.is_err() || !scale.is_finite() {
            return;
        }
        let before = self.scale();
        let scale = scale.clamp(MIN_ZOOM, MAX_ZOOM.max(self.fit_scale()));
        let (cx, cy) = self.center();
        let (ax, ay) = about.map_or((cx, cy), |(x, y)| (to_f32(x), to_f32(y)));
        // The picture's point under `about` stays under it.
        let ratio = scale / before;
        self.pan = (
            ax - cx - (ax - cx - self.pan.0) * ratio,
            ay - cy - (ay - cy - self.pan.1) * ratio,
        );
        self.zoom = Zoom::Scale(scale);
        self.clamp_pan();
    }

    /// Whether the picture is larger than its viewport, so it pans.
    #[must_use]
    pub fn pans(&self) -> bool {
        let (width, height) = self.shown_size();
        width > to_f32(self.viewport.width()) + 0.5 || height > to_f32(self.viewport.height()) + 0.5
    }

    /// The zoom keys: `+` or `=` in, `-` out, `0` fits and `1` shows the
    /// actual size. Returns whether it took `key`.
    pub fn key(&mut self, key: u32, modifiers: u32) -> bool {
        if modifiers & CONTROL != 0 {
            return false;
        }
        match key {
            KEY_EQUAL | KEY_KPPLUS => self.zoom_in(),
            KEY_MINUS | KEY_KPMINUS => self.zoom_out(),
            KEY_0 => self.fit(),
            KEY_1 => self.actual_size(),
            _ => return false,
        }
        true
    }

    /// Pans by dragging while the picture is larger than its viewport.
    /// Returns whether it must be drawn again.
    pub fn on_pointer(&mut self, event: PointerEvent) -> bool {
        match event {
            PointerEvent::Motion { x, y } => {
                let was = self.hovered;
                self.hovered = self.viewport.contains(x, y);
                if let Some((from, pan)) = self.drag {
                    self.pan = (pan.0 + to_f32(x - from.0), pan.1 + to_f32(y - from.1));
                    self.clamp_pan();
                    return true;
                }
                was != self.hovered
            }
            PointerEvent::Press { x, y, .. } => {
                if self.viewport.contains(x, y) && self.pans() {
                    self.drag = Some(((x, y), self.pan));
                    return true;
                }
                false
            }
            PointerEvent::Release { .. } | PointerEvent::Menu { .. } => self.drag.take().is_some(),
            PointerEvent::Leave => {
                self.hovered = false;
                self.drag.take().is_some()
            }
        }
    }

    /// A scroll of `delta` pixels, across and down, at `x`, `y`: with
    /// `Ctrl` held, down zooms about the pointer, else it pans a picture
    /// larger than its viewport either way. Returns whether it must be
    /// drawn again.
    pub fn on_scroll(&mut self, x: i32, y: i32, (dx, dy): (f32, f32), ctrl: bool) -> bool {
        if !self.viewport.contains(x, y) || self.picture.is_err() {
            return false;
        }
        if ctrl {
            if dy == 0.0 {
                return false;
            }
            let factor = (-dy * SCROLL_ZOOM_PER_PIXEL).exp();
            self.zoom_to(self.scale() * factor, Some((x, y)));
            return true;
        }
        if !self.pans() {
            return false;
        }
        let before = self.pan;
        self.pan = (self.pan.0 - dx, self.pan.1 - dy);
        self.clamp_pan();
        self.pan != before
    }

    /// The cursor over the viewport: a hand to grab a picture that pans.
    #[must_use]
    pub fn cursor(&self) -> Option<&'static str> {
        if self.drag.is_some() {
            Some("grabbing")
        } else if self.hovered && self.pans() {
            Some("grab")
        } else {
            None
        }
    }

    /// The picture's size as shown, in screen pixels.
    fn shown_size(&self) -> (f32, f32) {
        let Some(picture) = self.picture() else {
            return (0.0, 0.0);
        };
        let scale = self.scale();
        let (width, height) = picture.size;
        (to_f32(side(width)) * scale, to_f32(side(height)) * scale)
    }

    fn center(&self) -> (f32, f32) {
        (
            to_f32(self.viewport.x()) + to_f32(self.viewport.width()) / 2.0,
            to_f32(self.viewport.y()) + to_f32(self.viewport.height()) / 2.0,
        )
    }

    /// Keeps the picture over its viewport: centered along a side it
    /// fits, else with no gap at either end.
    fn clamp_pan(&mut self) {
        let (width, height) = self.shown_size();
        let room = |shown: f32, viewport: i32| ((shown - to_f32(viewport)) / 2.0).max(0.0);
        let (x, y) = (
            room(width, self.viewport.width()),
            room(height, self.viewport.height()),
        );
        self.pan = (self.pan.0.clamp(-x, x), self.pan.1.clamp(-y, y));
    }

    /// Draws the picture centered in `rect`, over a checkerboard where it
    /// is transparent, or why there is none.
    pub fn render<A: Copy + PartialEq>(&mut self, ui: &mut Ui<'_, A>, rect: Rect) {
        self.viewport = rect;
        self.clamp_pan();
        let palette = ui.palette;
        if let Err(error) = &self.picture {
            ui.label_in(&error.to_string(), rect, CAPTION, palette.text_muted, true);
            return;
        }
        let (width, height) = self.shown_size();
        let (cx, cy) = self.center();
        let left = cx + self.pan.0 - width / 2.0;
        let top = cy + self.pan.1 - height / 2.0;
        let scale = ui.scale();
        let device = to_f32(scale);
        // The picture's whole pixels on the device, within the viewport.
        let Some(shown) = Rect::new(
            to_i32((left * device).round()),
            to_i32((top * device).round()),
            to_i32((width * device).round()).max(1),
            to_i32((height * device).round()).max(1),
        ) else {
            return;
        };
        let Some(visible) = shown.intersect(rect.scale(scale)) else {
            return;
        };
        let (opaque, vector) = self
            .picture()
            .map_or((true, false), |picture| (picture.opaque, picture.vector));
        // Zoomed far into a raster picture, its pixels show as squares.
        let crisp = !vector && self.scale() >= CRISP_ZOOM;
        if !opaque {
            self.draw_checker(ui.pixmap(), visible, scale, palette.dark);
        }
        let zoom = to_f32(shown.width()) / to_f32(self.picture_width());
        let level = self.level_for(zoom);
        let Some(source) = self.source(level) else {
            return;
        };
        let (sx, sy) = (
            to_f32(shown.width()) / to_f32(draw::pixmap_width(source).max(1)),
            to_f32(shown.height()) / to_f32(draw::pixmap_height(source).max(1)),
        );
        let quality = if crisp {
            FilterQuality::Nearest
        } else {
            FilterQuality::Bicubic
        };
        let paint = Paint {
            shader: Pattern::new(
                source.as_ref(),
                SpreadMode::Pad,
                quality,
                1.0,
                Transform::from_row(sx, 0.0, 0.0, sy, to_f32(shown.x()), to_f32(shown.y())),
            ),
            ..Paint::default()
        };
        if let Some(area) = tiny_skia::Rect::from_xywh(
            to_f32(visible.x()),
            to_f32(visible.y()),
            to_f32(visible.width()),
            to_f32(visible.height()),
        ) {
            ui.pixmap()
                .fill_rect(area, &paint, Transform::identity(), None);
        }
    }

    /// The picture's pixmap's width.
    fn picture_width(&self) -> i32 {
        self.picture()
            .map_or(1, |picture| draw::pixmap_width(&picture.pixmap).max(1))
    }

    /// How many times the picture is halved to draw it at `zoom` of its
    /// pixmap: until it is within twice the size shown.
    fn level_for(&self, zoom: f32) -> usize {
        let mut level = 0;
        let mut zoom = zoom;
        let mut width = self.picture_width();
        while zoom < 0.5 && width > 1 {
            zoom *= 2.0;
            width /= 2;
            level += 1;
        }
        level
    }

    /// The picture halved `level` times, made as needed.
    fn source(&mut self, level: usize) -> Option<&Pixmap> {
        let picture = self.picture.as_ref().ok()?;
        while self.levels.len() < level {
            let from = self.levels.last().unwrap_or(&picture.pixmap);
            let half = draw::resample(
                from,
                (from.width() / 2).max(1),
                (from.height() / 2).max(1),
                FilterQuality::Bilinear,
            )?;
            self.levels.push(half);
        }
        Some(match level {
            0 => &picture.pixmap,
            level => self.levels.get(level - 1)?,
        })
    }

    /// Fills the device rectangle `area` with the checkerboard of the
    /// light or `dark` scheme, at `scale`.
    fn draw_checker(&mut self, pixmap: &mut Pixmap, area: Rect, scale: i32, dark: bool) {
        if self
            .checker
            .as_ref()
            .is_none_or(|(at, was_dark, _)| (*at, *was_dark) != (scale, dark))
        {
            self.checker = checker_tile(scale, dark).map(|tile| (scale, dark, tile));
        }
        let Some((_, _, tile)) = &self.checker else {
            return;
        };
        let paint = Paint {
            shader: Pattern::new(
                tile.as_ref(),
                SpreadMode::Repeat,
                FilterQuality::Nearest,
                1.0,
                Transform::identity(),
            ),
            ..Paint::default()
        };
        if let Some(area) = tiny_skia::Rect::from_xywh(
            to_f32(area.x()),
            to_f32(area.y()),
            to_f32(area.width()),
            to_f32(area.height()),
        ) {
            pixmap.fill_rect(area, &paint, Transform::identity(), None);
        }
    }
}

/// A side in pixels, at least one, as a float's base.
fn side(pixels: u32) -> i32 {
    i32::try_from(pixels).unwrap_or(i32::MAX).max(1)
}

/// Two squares by two of the checkerboard, at `scale`: soft greys that sit
/// quietly behind a picture in the light or `dark` scheme.
fn checker_tile(scale: i32, dark: bool) -> Option<Pixmap> {
    let cell = u32::try_from(CHECKER * scale.max(1)).ok()?;
    let mut tile = Pixmap::new(cell * 2, cell * 2)?;
    let (a, b) = if dark {
        (rgb(0x2E, 0x31, 0x38), rgb(0x3A, 0x3E, 0x46))
    } else {
        (rgb(0xFF, 0xFF, 0xFF), rgb(0xE9, 0xEB, 0xEF))
    };
    let width = cell * 2;
    for (index, pixel) in tile.pixels_mut().iter_mut().enumerate() {
        let index = u32::try_from(index).unwrap_or(0);
        let (x, y) = (index % width / cell, index / width / cell);
        let color = if (x + y) % 2 == 0 { a } else { b };
        *pixel = PremultipliedColorU8::from_rgba(color.red(), color.green(), color.blue(), 255)
            .unwrap_or(*pixel);
    }
    Some(tile)
}

#[cfg(test)]
mod tests;
