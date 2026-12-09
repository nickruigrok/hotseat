//! The desktop's wallpapers: four built-in presets drawn with `tiny-skia`
//! at any size in light and dark, and custom PNG or WebP images drawn to
//! cover the screen.

use std::io::Cursor;

use hotseat_proto::{ColorScheme, Wallpaper, WallpaperPreset};
use image_webp::WebPDecoder;
use tiny_skia::{
    Color, ColorU8, FillRule, FilterQuality, GradientStop, IntSize, LinearGradient, Paint, Path,
    PathBuilder, Pattern, Pixmap, Point, RadialGradient, Rect, Shader, SpreadMode, Stroke,
    Transform,
};

use crate::shell::to_f32;

/// The widest or tallest custom image decoded, so a small file can't ask
/// for a huge allocation.
const MAX_IMAGE_SIDE: u32 = 4096;
/// What shows through a custom image's transparent parts, so the desktop
/// and the glass over it stay opaque: the presets' own base, light and dark.
const IMAGE_BASE: [u32; 2] = [0xD5_E2F2, 0x0E_131D];

/// `wallpaper` drawn at `width` by `height` for `scheme`. A custom image
/// that doesn't decode falls back to [`WallpaperPreset::Mist`]. `None`
/// only when the size can't be allocated.
#[must_use]
pub fn render(
    wallpaper: &Wallpaper,
    width: u32,
    height: u32,
    scheme: ColorScheme,
) -> Option<Pixmap> {
    let mut pixmap = Pixmap::new(width, height)?;
    let preset = match wallpaper {
        Wallpaper::Preset(preset) => *preset,
        Wallpaper::Image(image) => {
            if let Some(image) = decode_image(image.bytes()) {
                let base = match scheme {
                    ColorScheme::Light => IMAGE_BASE[0],
                    ColorScheme::Dark => IMAGE_BASE[1],
                };
                pixmap.fill(color(base, 255));
                cover(&mut pixmap, &image);
                return Some(pixmap);
            }
            WallpaperPreset::Mist
        }
    };
    let mut scene = Scene::new(&mut pixmap);
    let dark = scheme == ColorScheme::Dark;
    match preset {
        WallpaperPreset::Mist => scene.mist(dark),
        WallpaperPreset::Mesh => scene.mesh(dark),
        WallpaperPreset::Dunes => scene.dunes(dark),
        WallpaperPreset::Arcs => scene.arcs(dark),
    }
    Some(pixmap)
}

/// Whether `bytes` decodes as a custom wallpaper: a PNG or WebP image of
/// at most [`MAX_IMAGE_SIDE`] on a side.
#[must_use]
pub fn decodes(bytes: &[u8]) -> bool {
    decode_image(bytes).is_some()
}

/// A PNG or WebP image as a premultiplied pixmap, or `None` when it
/// doesn't decode or is larger than [`MAX_IMAGE_SIDE`] on a side.
fn decode_image(bytes: &[u8]) -> Option<Pixmap> {
    if let Some((width, height)) = crate::apps::png_size(bytes) {
        if width == 0 || height == 0 || width > MAX_IMAGE_SIDE || height > MAX_IMAGE_SIDE {
            return None;
        }
        return Pixmap::decode_png(bytes).ok();
    }
    decode_webp(bytes)
}

/// A WebP image as a premultiplied pixmap, or `None` when it doesn't
/// decode or is larger than [`MAX_IMAGE_SIDE`] on a side.
fn decode_webp(webp: &[u8]) -> Option<Pixmap> {
    let mut decoder = WebPDecoder::new(Cursor::new(webp)).ok()?;
    let (width, height) = decoder.dimensions();
    if width > MAX_IMAGE_SIDE || height > MAX_IMAGE_SIDE {
        return None;
    }
    let mut data = vec![0; decoder.output_buffer_size()?];
    decoder.read_image(&mut data).ok()?;
    let rgba = if decoder.has_alpha() {
        for pixel in data.as_chunks_mut::<4>().0 {
            let [r, g, b, a] = *pixel;
            let color = ColorU8::from_rgba(r, g, b, a).premultiply();
            *pixel = [color.red(), color.green(), color.blue(), color.alpha()];
        }
        data
    } else {
        data.as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[r, g, b]| [r, g, b, 255])
            .collect()
    };
    Pixmap::from_vec(rgba, IntSize::from_wh(width, height)?)
}

/// Draws `image` scaled to cover `pixmap`, centered.
fn cover(pixmap: &mut Pixmap, image: &Pixmap) {
    let (width, height) = (side(pixmap.width()), side(pixmap.height()));
    let (image_width, image_height) = (side(image.width()), side(image.height()));
    let scale = (width / image_width).max(height / image_height);
    let offset = (
        (width - image_width * scale) / 2.0,
        (height - image_height * scale) / 2.0,
    );
    let paint = Paint {
        shader: Pattern::new(
            image.as_ref(),
            SpreadMode::Pad,
            FilterQuality::Bicubic,
            1.0,
            Transform::from_row(scale, 0.0, 0.0, scale, offset.0, offset.1),
        ),
        ..Paint::default()
    };
    if let Some(rect) = Rect::from_xywh(0.0, 0.0, width, height) {
        pixmap.fill_rect(rect, &paint, Transform::identity(), None);
    }
}

fn side(pixels: u32) -> f32 {
    to_f32(i32::try_from(pixels).unwrap_or(i32::MAX).max(1))
}

/// `0xRRGGBB` at `alpha`.
fn color(rgb: u32, alpha: u8) -> Color {
    let [_, r, g, b] = rgb.to_be_bytes();
    Color::from_rgba8(r, g, b, alpha)
}

/// A gradient's stops: `(position, 0xRRGGBB, alpha)`.
fn stops(stops: &[(f32, u32, u8)]) -> Vec<GradientStop> {
    stops
        .iter()
        .map(|&(position, rgb, alpha)| GradientStop::new(position, color(rgb, alpha)))
        .collect()
}

/// A path through points given as fractions of the screen.
#[derive(Clone, Copy)]
struct Curve {
    start: (f32, f32),
    first: (f32, f32),
    second: (f32, f32),
    end: (f32, f32),
}

/// A wallpaper being drawn, in coordinates that are fractions of its
/// width and height.
struct Scene<'a> {
    pixmap: &'a mut Pixmap,
    width: f32,
    height: f32,
}

impl<'a> Scene<'a> {
    fn new(pixmap: &'a mut Pixmap) -> Self {
        let (width, height) = (side(pixmap.width()), side(pixmap.height()));
        Self {
            pixmap,
            width,
            height,
        }
    }

    fn point(&self, (x, y): (f32, f32)) -> Point {
        Point::from_xy(x * self.width, y * self.height)
    }

    /// A hairline's width: one pixel on a full screen, thinner on a
    /// thumbnail.
    fn hairline(&self) -> f32 {
        (self.width.min(self.height) / 900.0).clamp(0.5, 2.0)
    }

    fn fill(&mut self, path: Option<&Path>, shader: Option<Shader<'static>>) {
        let Some(shader) = shader else {
            return;
        };
        let paint = Paint {
            shader,
            anti_alias: true,
            ..Paint::default()
        };
        match path {
            Some(path) => {
                self.pixmap
                    .fill_path(path, &paint, FillRule::Winding, Transform::identity(), None);
            }
            None => {
                if let Some(rect) = Rect::from_xywh(0.0, 0.0, self.width, self.height) {
                    self.pixmap
                        .fill_rect(rect, &paint, Transform::identity(), None);
                }
            }
        }
    }

    /// A linear gradient from `from` to `to` over the whole screen.
    fn linear(&mut self, from: (f32, f32), to: (f32, f32), colors: &[(f32, u32, u8)]) {
        let shader = LinearGradient::new(
            self.point(from),
            self.point(to),
            stops(colors),
            SpreadMode::Pad,
            Transform::identity(),
        );
        self.fill(None, shader);
    }

    /// A soft elliptical glow of `rgb` at `alpha` around `center`, fading
    /// out at `radius` (fractions of the width and height).
    fn glow(&mut self, center: (f32, f32), radius: (f32, f32), rgb: u32, alpha: u8) {
        let center = self.point(center);
        let shader = RadialGradient::new(
            Point::zero(),
            0.0,
            Point::zero(),
            1.0,
            stops(&[(0.0, rgb, alpha), (0.5, rgb, alpha / 5 * 2), (1.0, rgb, 0)]),
            SpreadMode::Pad,
            Transform::from_row(
                radius.0 * self.width,
                0.0,
                0.0,
                radius.1 * self.height,
                center.x,
                center.y,
            ),
        );
        self.fill(None, shader);
    }

    fn curve(&self, curve: Curve) -> PathBuilder {
        let mut path = PathBuilder::new();
        let start = self.point(curve.start);
        let (first, second, end) = (
            self.point(curve.first),
            self.point(curve.second),
            self.point(curve.end),
        );
        path.move_to(start.x, start.y);
        path.cubic_to(first.x, first.y, second.x, second.y, end.x, end.y);
        path
    }

    /// The area under `curve` to the bottom edge, shaded from `top` at the
    /// curve's highest point to `bottom` at the screen's bottom.
    fn band(&mut self, curve: Curve, top: (u32, u8), bottom: (u32, u8)) {
        let mut path = self.curve(curve);
        let below = self.point((1.05, 1.05));
        path.line_to(below.x, below.y);
        let below = self.point((-0.05, 1.05));
        path.line_to(below.x, below.y);
        path.close();
        let highest = curve
            .start
            .1
            .min(curve.end.1)
            .min(curve.first.1)
            .min(curve.second.1);
        let shader = LinearGradient::new(
            self.point((0.0, highest)),
            self.point((0.0, 1.0)),
            stops(&[(0.0, top.0, top.1), (1.0, bottom.0, bottom.1)]),
            SpreadMode::Pad,
            Transform::identity(),
        );
        self.fill(path.finish().as_ref(), shader);
    }

    /// A hairline along `curve`.
    fn crest(&mut self, curve: Curve, rgb: u32, alpha: u8) {
        if let Some(path) = self.curve(curve).finish() {
            let mut paint = Paint::default();
            paint.set_color(color(rgb, alpha));
            let stroke = Stroke {
                width: self.hairline(),
                ..Stroke::default()
            };
            self.pixmap
                .stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    /// A frosted circle at `center` whose `radius` is a fraction of the
    /// shorter side: a fill fading from its top-left, and a rim.
    fn frosted(&mut self, center: (f32, f32), radius: f32, fill: [(u32, u8); 2], rim: (u32, u8)) {
        let center = self.point(center);
        let radius = radius * self.width.min(self.height);
        let Some(path) = PathBuilder::from_circle(center.x, center.y, radius) else {
            return;
        };
        let shader = LinearGradient::new(
            Point::from_xy(center.x - radius, center.y - radius),
            Point::from_xy(center.x + radius, center.y + radius),
            stops(&[(0.0, fill[0].0, fill[0].1), (1.0, fill[1].0, fill[1].1)]),
            SpreadMode::Pad,
            Transform::identity(),
        );
        self.fill(Some(&path), shader);
        let mut paint = Paint::default();
        paint.set_color(color(rim.0, rim.1));
        let stroke = Stroke {
            width: self.hairline() * 1.5,
            ..Stroke::default()
        };
        self.pixmap
            .stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }

    fn mist(&mut self, dark: bool) {
        let ribbons = [
            Curve {
                start: (-0.05, 0.76),
                first: (0.28, 0.50),
                second: (0.68, 0.62),
                end: (1.05, 0.34),
            },
            Curve {
                start: (-0.05, 0.88),
                first: (0.35, 0.66),
                second: (0.72, 0.76),
                end: (1.05, 0.52),
            },
        ];
        if dark {
            self.linear(
                (0.0, 0.0),
                (0.25, 1.0),
                &[
                    (0.0, 0x0E_131D, 255),
                    (0.52, 0x14_1C2B, 255),
                    (1.0, 0x1A_2539, 255),
                ],
            );
            self.glow((0.72, 0.24), (0.56, 0.46), 0x3B_6BB8, 62);
            self.glow((0.22, 0.78), (0.55, 0.45), 0x23_4374, 55);
            self.band(ribbons[0], (0x52_82CC, 42), (0x14_1E30, 8));
            self.band(ribbons[1], (0x2B_4776, 52), (0x0E_131D, 10));
        } else {
            self.linear(
                (0.0, 0.0),
                (0.25, 1.0),
                &[
                    (0.0, 0xD5_E2F2, 255),
                    (0.52, 0xC0_D4EC, 255),
                    (1.0, 0xA6_C1E4, 255),
                ],
            );
            self.glow((0.72, 0.24), (0.56, 0.46), 0xEC_F3FC, 155);
            self.glow((0.22, 0.78), (0.55, 0.45), 0x96_B7E2, 130);
            self.band(ribbons[0], (0xEB_F2FC, 120), (0x9B_BCE6, 30));
            self.band(ribbons[1], (0x8E_B2E2, 115), (0xC5_D9F2, 25));
        }
    }

    fn mesh(&mut self, dark: bool) {
        let centers = [(0.18, 0.22), (0.82, 0.28), (0.56, 0.82), (0.14, 0.85)];
        let (base, glows) = if dark {
            (
                [0x11_1319, 0x15_1821],
                [
                    (0x25_4A8A, 110),
                    (0x36_2F6B, 92),
                    (0x19_485B, 85),
                    (0x1E_2433, 80),
                ],
            )
        } else {
            (
                [0xCE_DBEE, 0xBD_CDE5],
                [
                    (0x9E_C2F5, 175),
                    (0xC3_BCEE, 155),
                    (0xA1_D3E0, 145),
                    (0xE5_EBF5, 145),
                ],
            )
        };
        self.linear(
            (0.0, 0.0),
            (1.0, 1.0),
            &[(0.0, base[0], 255), (1.0, base[1], 255)],
        );
        for (center, (rgb, alpha)) in centers.into_iter().zip(glows) {
            self.glow(center, (0.52, 0.62), rgb, alpha);
        }
    }

    fn dunes(&mut self, dark: bool) {
        let waves = [
            ((-0.05, 0.42), (0.30, 0.30), (0.62, 0.56), (1.05, 0.40)),
            ((-0.05, 0.56), (0.25, 0.46), (0.70, 0.68), (1.05, 0.52)),
            ((-0.05, 0.70), (0.35, 0.60), (0.66, 0.80), (1.05, 0.66)),
            ((-0.05, 0.84), (0.30, 0.76), (0.72, 0.92), (1.05, 0.80)),
        ]
        .map(|(start, first, second, end)| Curve {
            start,
            first,
            second,
            end,
        });
        let (base, fills, crest) = if dark {
            (
                [0x11_151E, 0x18_202E],
                [
                    [0x17_1F2D, 0x13_1A26],
                    [0x1B_2536, 0x16_1E2C],
                    [0x20_2C40, 0x19_2232],
                    [0x25_334A, 0x1C_2638],
                ],
                (0x7B_A4E0, 70),
            )
        } else {
            (
                [0xD7_E3F2, 0xC4_D5EA],
                [
                    [0xC8_D8EC, 0xB8_CCE5],
                    [0xBA_CEE6, 0xA9_C0DF],
                    [0xAA_C2DF, 0x98_B4D7],
                    [0x9A_B6D8, 0x89_A8CF],
                ],
                (0xEF_F5FC, 210),
            )
        };
        self.linear(
            (0.0, 0.0),
            (0.3, 1.0),
            &[(0.0, base[0], 255), (1.0, base[1], 255)],
        );
        for (wave, [top, bottom]) in waves.into_iter().zip(fills) {
            self.band(wave, (top, 255), (bottom, 255));
            self.crest(wave, crest.0, crest.1);
        }
    }

    fn arcs(&mut self, dark: bool) {
        let circles = [
            ((0.76, 0.34), 0.44),
            ((0.30, 0.78), 0.48),
            ((0.62, 0.70), 0.34),
        ];
        let (base, glow, fills, rim) = if dark {
            (
                [0x12_141A, 0x19_1D27],
                (0x2D_5294, 78),
                [
                    [(0x3A_64A8, 46), (0x3A_64A8, 8)],
                    [(0x46_536E, 44), (0x46_536E, 8)],
                    [(0x2F_5596, 52), (0x2F_5596, 10)],
                ],
                (0x7E_A8EA, 72),
            )
        } else {
            (
                [0xCF_DCEE, 0xB8_CAE4],
                (0x9E_C0F0, 130),
                [
                    [(0xF5_F9FF, 92), (0xF5_F9FF, 18)],
                    [(0xE8_F0FB, 80), (0xE8_F0FB, 14)],
                    [(0xF0_F5FD, 96), (0xF0_F5FD, 20)],
                ],
                (0xF5_F9FF, 190),
            )
        };
        self.linear(
            (0.0, 0.0),
            (0.3, 1.0),
            &[(0.0, base[0], 255), (1.0, base[1], 255)],
        );
        self.glow((0.65, 0.42), (0.5, 0.6), glow.0, glow.1);
        for ((center, radius), fill) in circles.into_iter().zip(fills) {
            self.frosted(center, radius, fill, rim);
        }
    }
}

#[cfg(test)]
mod tests {
    use hotseat_proto::WallpaperImage;

    use super::*;

    #[test]
    fn every_preset_draws_opaque_and_distinct_in_both_schemes() {
        let mut seen = Vec::new();
        for scheme in [ColorScheme::Light, ColorScheme::Dark] {
            for preset in WallpaperPreset::ALL {
                let pixmap = render(&Wallpaper::Preset(preset), 96, 60, scheme).expect("allocates");
                assert!(
                    pixmap.pixels().iter().all(|pixel| pixel.alpha() == 255),
                    "{preset:?} {scheme:?} is opaque"
                );
                assert!(!seen.contains(&pixmap), "{preset:?} {scheme:?} is its own");
                seen.push(pixmap);
            }
        }
    }

    #[test]
    fn a_custom_image_covers_the_screen() {
        let mut webp = Vec::new();
        image_webp::WebPEncoder::new(&mut webp)
            .encode(
                &[20, 160, 90].repeat(8 * 2),
                8,
                2,
                image_webp::ColorType::Rgb8,
            )
            .expect("encodes");
        let image = Wallpaper::Image(WallpaperImage::new(webp).expect("WebP"));
        let pixmap = render(&image, 40, 30, ColorScheme::Light).expect("allocates");
        for (x, y) in [(0, 0), (39, 29), (20, 15)] {
            assert_eq!(
                pixmap.pixel(x, y).map(|pixel| pixel.demultiply()),
                Some(ColorU8::from_rgba(20, 160, 90, 255)),
                "({x}, {y})"
            );
        }
    }

    #[test]
    fn a_transparent_image_draws_opaque_in_both_schemes() {
        let mut webp = Vec::new();
        let rgba = [[20, 160, 90, 0], [20, 160, 90, 128]].concat().repeat(8);
        image_webp::WebPEncoder::new(&mut webp)
            .encode(&rgba, 4, 4, image_webp::ColorType::Rgba8)
            .expect("encodes");
        let image = Wallpaper::Image(WallpaperImage::new(webp).expect("WebP"));
        for scheme in [ColorScheme::Light, ColorScheme::Dark] {
            let pixmap = render(&image, 40, 30, scheme).expect("allocates");
            assert!(
                pixmap.pixels().iter().all(|pixel| pixel.alpha() == 255),
                "{scheme:?} is opaque"
            );
        }
    }

    #[test]
    fn a_custom_png_covers_the_screen_and_rejects_oversized_headers() {
        let mut src = Pixmap::new(8, 2).expect("allocates");
        src.fill(Color::from_rgba8(30, 110, 210, 180));
        let png = src.encode_png().expect("encodes");
        let image = Wallpaper::Image(WallpaperImage::new(png.clone()).expect("PNG"));
        let pixmap = render(&image, 40, 30, ColorScheme::Dark).expect("allocates");
        assert!(pixmap.pixels().iter().all(|pixel| pixel.alpha() == 255));
        assert!(decodes(&png));

        let mut giant = png;
        giant[16..20].copy_from_slice(&(MAX_IMAGE_SIDE + 1).to_be_bytes());
        assert!(!decodes(&giant), "oversized PNG header is refused");
    }

    #[test]
    fn an_image_that_does_not_decode_falls_back_to_mist() {
        let mut broken = b"RIFF\0\0\0\0WEBP".to_vec();
        broken.resize(64, 7);
        let image = Wallpaper::Image(WallpaperImage::new(broken).expect("a WebP header"));
        let mist = Wallpaper::Preset(WallpaperPreset::Mist);
        assert_eq!(
            render(&image, 40, 30, ColorScheme::Dark),
            render(&mist, 40, 30, ColorScheme::Dark)
        );
    }
}
