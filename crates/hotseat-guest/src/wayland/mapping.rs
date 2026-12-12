//! How a surface's buffer maps onto the surface: `wl_surface`'s buffer
//! scale and buffer transform.
//!
//! A surface is its buffer turned by the transform and divided by the
//! scale: a 200 by 100 buffer at scale 2 turned a quarter is a 50 by 100
//! surface. Window layout, damage and pointer coordinates are all in
//! surface coordinates; only the buffer's copy is in buffer pixels.

use tiny_skia::{FilterQuality, Paint, Pattern, Pixmap, SpreadMode, Transform};
use wayland_server::protocol::wl_output::Transform as BufferTransform;

use crate::damage::Rect;
use crate::ui::draw;

/// How a committed buffer maps onto its surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Mapping {
    /// Buffer pixels per surface pixel, at least 1.
    pub(super) scale: i32,
    /// How the app turned its buffer: the compositor turns it back.
    pub(super) transform: BufferTransform,
}

impl Default for Mapping {
    fn default() -> Self {
        Self {
            scale: 1,
            transform: BufferTransform::Normal,
        }
    }
}

impl Mapping {
    /// Whether the transform turns the buffer a quarter, so its sides swap.
    fn swaps_sides(self) -> bool {
        matches!(
            self.transform,
            BufferTransform::_90
                | BufferTransform::_270
                | BufferTransform::Flipped90
                | BufferTransform::Flipped270
        )
    }

    /// The surface's size for a `width` by `height` buffer, or `None` when
    /// a side isn't a whole multiple of the scale (`wl_surface`'s
    /// `invalid_size`).
    pub(super) fn surface_size(self, width: u32, height: u32) -> Option<(i32, i32)> {
        let (width, height) = (i32::try_from(width).ok()?, i32::try_from(height).ok()?);
        if self.scale < 1 || width % self.scale != 0 || height % self.scale != 0 {
            return None;
        }
        let (width, height) = (width / self.scale, height / self.scale);
        if width < 1 || height < 1 {
            return None;
        }
        Some(if self.swaps_sides() {
            (height, width)
        } else {
            (width, height)
        })
    }

    /// Damage in a `buffer`-sized buffer, in surface coordinates: clipped
    /// to the buffer, turned and divided by the scale, rounded out to whole
    /// surface pixels.
    pub(super) fn to_surface(self, rect: Rect, buffer: (i32, i32)) -> Option<Rect> {
        let rect = rect.intersect(Rect::new(0, 0, buffer.0, buffer.1)?)?;
        let turned = turn(rect, self.transform, buffer.0, buffer.1);
        let scale = self.scale.max(1);
        let (x, y) = (turned.x() / scale, turned.y() / scale);
        // Never negative once clipped, so rounding up is a carry.
        let up = |value: i32| value / scale + i32::from(value % scale != 0);
        let (right, bottom) = (up(turned.right()), up(turned.bottom()));
        Rect::new(x, y, right - x, bottom - y)
    }

    /// Damage on a `surface`-sized surface, in buffer pixels: clipped to the
    /// surface, multiplied by the scale and turned back.
    pub(super) fn to_buffer(self, rect: Rect, surface: (i32, i32)) -> Option<Rect> {
        let rect = rect.intersect(Rect::new(0, 0, surface.0, surface.1)?)?;
        let scale = self.scale.max(1);
        let scaled = Rect::new(
            rect.x().checked_mul(scale)?,
            rect.y().checked_mul(scale)?,
            rect.width().checked_mul(scale)?,
            rect.height().checked_mul(scale)?,
        )?;
        let (width, height) = (surface.0.checked_mul(scale)?, surface.1.checked_mul(scale)?);
        Some(turn(scaled, invert(self.transform), width, height))
    }

    /// Draws `buffer` onto `canvas`, whose pixels are `output` to a surface
    /// pixel, as the surface it maps to, its top-left corner at surface
    /// point `x`, `y`; only the canvas pixels in `clip` change, each as a
    /// whole draw would leave it. A buffer at the output's scale, unturned,
    /// is copied pixel for pixel; one at another scale, such as a 1x app's
    /// on a 2x screen, is smoothly resampled. An `opaque` buffer at the
    /// output's scale, unturned, covers what is under it: its rows are
    /// copied as they are, with no blending.
    pub(super) fn draw(
        self,
        canvas: &mut Pixmap,
        buffer: &Pixmap,
        opaque: bool,
        (x, y): (i32, i32),
        output: i32,
        clip: Rect,
    ) {
        let output = output.max(1);
        let scale = self.scale.max(1);
        let Some((width, height)) = self.surface_size(buffer.width(), buffer.height()) else {
            return;
        };
        let (x, y) = (x.saturating_mul(output), y.saturating_mul(output));
        // Whole canvas pixels, as a surface is whole surface pixels: only
        // what shows is drawn, so a surface an app put far off its window
        // can't overflow the drawing's coordinates.
        let Some(to) = Rect::new(
            x,
            y,
            width.saturating_mul(output),
            height.saturating_mul(output),
        )
        .and_then(|to| to.intersect(clip)) else {
            return;
        };
        let unturned = scale == output && self.transform == BufferTransform::Normal;
        if opaque && unturned {
            draw::copy_from(buffer, (x, y), canvas, to);
            return;
        }
        let Some(to) = tiny_skia::Rect::from_xywh(
            to_f32(to.x()),
            to_f32(to.y()),
            to_f32(to.width()),
            to_f32(to.height()),
        ) else {
            return;
        };
        let (left, top) = (to_f32(x), to_f32(y));
        let (quality, matrix) = if scale == output && self.transform == BufferTransform::Normal {
            (FilterQuality::Nearest, Transform::from_translate(left, top))
        } else {
            // Turning alone moves whole pixels; scaling blends them.
            let quality = if scale == output {
                FilterQuality::Nearest
            } else {
                FilterQuality::Bilinear
            };
            let ratio = to_f32(output) / to_f32(scale);
            let matrix = self
                .matrix(buffer.width(), buffer.height())
                .post_scale(ratio, ratio)
                .post_translate(left, top);
            (quality, matrix)
        };
        // As `Pixmap::draw_pixmap` draws, filling only `to`.
        let paint = Paint {
            shader: Pattern::new(buffer.as_ref(), SpreadMode::Pad, quality, 1.0, matrix),
            anti_alias: false,
            ..Paint::default()
        };
        canvas.fill_rect(to, &paint, Transform::identity(), None);
    }

    /// Maps a point in a `width` by `height` buffer to the turned buffer,
    /// as [`turn`] maps rectangles.
    fn matrix(self, width: u32, height: u32) -> Transform {
        let (w, h) = (
            to_f32(i32::try_from(width).unwrap_or(i32::MAX)),
            to_f32(i32::try_from(height).unwrap_or(i32::MAX)),
        );
        // x' = sx·x + kx·y + tx, y' = ky·x + sy·y + ty.
        let (sx, ky, kx, sy, tx, ty) = match self.transform {
            BufferTransform::_90 => (0.0, 1.0, -1.0, 0.0, h, 0.0),
            BufferTransform::_180 => (-1.0, 0.0, 0.0, -1.0, w, h),
            BufferTransform::_270 => (0.0, -1.0, 1.0, 0.0, 0.0, w),
            BufferTransform::Flipped => (-1.0, 0.0, 0.0, 1.0, w, 0.0),
            BufferTransform::Flipped90 => (0.0, 1.0, 1.0, 0.0, 0.0, 0.0),
            BufferTransform::Flipped180 => (1.0, 0.0, 0.0, -1.0, 0.0, h),
            BufferTransform::Flipped270 => (0.0, -1.0, -1.0, 0.0, h, w),
            _ => return Transform::identity(),
        };
        Transform::from_row(sx, ky, kx, sy, tx, ty)
    }
}

/// Where `rect`, inside a `width` by `height` space, lands when the space
/// is turned by `transform` the way a surface turns its buffer: `_90`
/// moves the top-left corner to the top right.
fn turn(rect: Rect, transform: BufferTransform, width: i32, height: i32) -> Rect {
    let (x, y, w, h) = (rect.x(), rect.y(), rect.width(), rect.height());
    let (from_right, from_bottom) = (width - x - w, height - y - h);
    let (x, y, w, h) = match transform {
        BufferTransform::_90 => (from_bottom, x, h, w),
        BufferTransform::_180 => (from_right, from_bottom, w, h),
        BufferTransform::_270 => (y, from_right, h, w),
        BufferTransform::Flipped => (from_right, y, w, h),
        BufferTransform::Flipped90 => (y, x, h, w),
        BufferTransform::Flipped180 => (x, from_bottom, w, h),
        BufferTransform::Flipped270 => (from_bottom, from_right, h, w),
        _ => (x, y, w, h),
    };
    Rect::new_clamped(x, y, w, h)
}

/// The transform that undoes `transform`.
fn invert(transform: BufferTransform) -> BufferTransform {
    match transform {
        BufferTransform::_90 => BufferTransform::_270,
        BufferTransform::_270 => BufferTransform::_90,
        other => other,
    }
}

/// A surface coordinate as `f32` for drawing.
#[expect(
    clippy::cast_precision_loss,
    reason = "drawn surfaces overlap the screen, far below 2^24, where f32 is exact"
)]
const fn to_f32(value: i32) -> f32 {
    value as f32
}

#[cfg(test)]
mod tests {
    use tiny_skia::{ColorU8, Point};

    use super::*;

    const ALL: [BufferTransform; 8] = [
        BufferTransform::Normal,
        BufferTransform::_90,
        BufferTransform::_180,
        BufferTransform::_270,
        BufferTransform::Flipped,
        BufferTransform::Flipped90,
        BufferTransform::Flipped180,
        BufferTransform::Flipped270,
    ];

    fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect::new(x, y, width, height).expect("non-empty")
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "the test's points are a few pixels from the origin"
    )]
    fn floor(value: f32) -> i32 {
        value.floor() as i32
    }

    fn mapping(scale: i32, transform: BufferTransform) -> Mapping {
        Mapping { scale, transform }
    }

    #[test]
    fn the_surface_is_the_buffer_turned_and_divided_by_its_scale() {
        assert_eq!(Mapping::default().surface_size(200, 100), Some((200, 100)));
        assert_eq!(
            mapping(2, BufferTransform::Normal).surface_size(200, 100),
            Some((100, 50))
        );
        assert_eq!(
            mapping(2, BufferTransform::_90).surface_size(200, 100),
            Some((50, 100))
        );
        assert_eq!(
            mapping(1, BufferTransform::Flipped270).surface_size(3, 7),
            Some((7, 3))
        );
        // A side that isn't a multiple of the scale is invalid.
        assert_eq!(
            mapping(2, BufferTransform::Normal).surface_size(201, 100),
            None
        );
        assert_eq!(mapping(3, BufferTransform::_90).surface_size(9, 10), None);
    }

    #[test]
    fn damage_maps_where_its_pixels_are_drawn() {
        // A pixel of the buffer lands where drawing puts it, for every
        // transform, both ways.
        let buffer = (6, 4);
        for transform in ALL {
            let map = mapping(1, transform);
            let surface = map.surface_size(6, 4).expect("valid");
            let matrix = map.matrix(6, 4);
            for (x, y) in [(0, 0), (5, 0), (0, 3), (2, 1)] {
                let mut center = Point::from_xy(to_f32(x) + 0.5, to_f32(y) + 0.5);
                matrix.map_point(&mut center);
                let pixel = rect(x, y, 1, 1);
                let on_surface = map.to_surface(pixel, buffer).expect("inside");
                assert!(
                    on_surface.contains(floor(center.x), floor(center.y)),
                    "{transform:?} ({x}, {y}) went to {on_surface:?}, drawn at {center:?}"
                );
                assert_eq!(
                    map.to_buffer(on_surface, surface),
                    Some(pixel),
                    "{transform:?}"
                );
            }
        }
    }

    #[test]
    fn scaled_damage_rounds_out_to_whole_surface_pixels() {
        let map = mapping(2, BufferTransform::Normal);
        assert_eq!(
            map.to_surface(rect(3, 3, 2, 2), (200, 200)),
            Some(rect(1, 1, 2, 2))
        );
        assert_eq!(
            map.to_buffer(rect(1, 1, 2, 2), (100, 100)),
            Some(rect(2, 2, 4, 4))
        );
        // Damage past the buffer is clipped; damage outside it is none.
        assert_eq!(
            map.to_surface(rect(0, 0, i32::MAX, i32::MAX), (200, 200)),
            Some(rect(0, 0, 100, 100))
        );
        assert_eq!(map.to_surface(rect(500, 0, 10, 10), (200, 200)), None);
        let turned = mapping(2, BufferTransform::_270);
        assert_eq!(
            turned.to_buffer(rect(0, 0, i32::MAX, i32::MAX), (50, 100)),
            Some(rect(0, 0, 200, 100))
        );
    }

    #[test]
    fn a_turned_scaled_buffer_draws_turned_at_its_surface_size() {
        // A 4 by 2 buffer at scale 2: red left half, blue right half.
        let mut buffer = Pixmap::new(4, 2).expect("buffer");
        let red = ColorU8::from_rgba(255, 0, 0, 255).premultiply();
        let blue = ColorU8::from_rgba(0, 0, 255, 255).premultiply();
        for (index, pixel) in buffer.pixels_mut().iter_mut().enumerate() {
            *pixel = if index % 4 < 2 { red } else { blue };
        }
        let at = |canvas: &Pixmap, x: u32, y: u32| {
            let color = canvas.pixel(x, y).expect("pixel");
            (color.red(), color.blue(), color.alpha())
        };

        let mut canvas = Pixmap::new(4, 4).expect("canvas");
        mapping(2, BufferTransform::Normal).draw(
            &mut canvas,
            &buffer,
            false,
            (1, 1),
            1,
            rect(0, 0, 4, 4),
        );
        assert_eq!(at(&canvas, 1, 1), (255, 0, 255));
        assert_eq!(at(&canvas, 2, 1), (0, 255, 255));
        assert_eq!(at(&canvas, 3, 1), (0, 0, 0), "a 2 by 1 surface");
        assert_eq!(at(&canvas, 1, 2), (0, 0, 0));

        // Turned a quarter: 1 by 2, the buffer's left half on top.
        let mut canvas = Pixmap::new(4, 4).expect("canvas");
        mapping(2, BufferTransform::_90).draw(
            &mut canvas,
            &buffer,
            false,
            (1, 1),
            1,
            rect(0, 0, 4, 4),
        );
        assert_eq!(at(&canvas, 1, 1), (255, 0, 255));
        assert_eq!(at(&canvas, 1, 2), (0, 255, 255));
        assert_eq!(at(&canvas, 2, 1), (0, 0, 0), "a 1 by 2 surface");
        assert_eq!(at(&canvas, 1, 3), (0, 0, 0));

        // On a 2x screen, every buffer pixel lands on one of the screen's
        // own, at its surface position doubled.
        let mut canvas = Pixmap::new(8, 8).expect("canvas");
        mapping(2, BufferTransform::Normal).draw(
            &mut canvas,
            &buffer,
            false,
            (1, 1),
            2,
            rect(0, 0, 8, 8),
        );
        for (x, color) in [(2, (255, 0, 255)), (3, (255, 0, 255)), (4, (0, 255, 255))] {
            assert_eq!(at(&canvas, x, 2), color, "column {x}");
        }
        assert_eq!(at(&canvas, 6, 2), (0, 0, 0), "4 by 2 on the screen");
        assert_eq!(at(&canvas, 2, 4), (0, 0, 0));

        // A 1x buffer on a 2x screen covers twice its size.
        let mut canvas = Pixmap::new(8, 8).expect("canvas");
        mapping(1, BufferTransform::Normal).draw(
            &mut canvas,
            &buffer,
            false,
            (0, 0),
            2,
            rect(0, 0, 8, 8),
        );
        assert_eq!(at(&canvas, 0, 0), (255, 0, 255));
        assert_eq!(at(&canvas, 7, 3), (0, 255, 255));
        assert_eq!(at(&canvas, 0, 4), (0, 0, 0), "8 by 4 on the screen");
    }

    #[test]
    fn a_draw_in_parts_leaves_each_pixel_as_a_whole_draw_does() {
        // A 6 by 4 buffer of distinct, partly transparent pixels.
        let mut buffer = Pixmap::new(6, 4).expect("buffer");
        for (index, pixel) in buffer.pixels_mut().iter_mut().enumerate() {
            let value = u8::try_from(index * 10).expect("small");
            *pixel =
                ColorU8::from_rgba(value, 255 - value, value / 2, 128 + value / 2).premultiply();
        }
        for transform in ALL {
            // Copied, turned, enlarged, shrunk and resampled by a third.
            for (scale, output) in [(1, 1), (1, 2), (2, 2), (2, 1), (2, 3)] {
                let map = mapping(scale, transform);
                let draw = |clips: &[Rect]| {
                    let mut canvas = Pixmap::new(24, 24).expect("canvas");
                    for &clip in clips {
                        map.draw(&mut canvas, &buffer, false, (1, 1), output, clip);
                    }
                    canvas
                };
                let whole = draw(&[rect(0, 0, 24, 24)]);
                let parts = draw(&[rect(0, 0, 5, 7), rect(5, 0, 19, 7), rect(0, 7, 24, 17)]);
                assert!(whole.data().iter().any(|&byte| byte != 0));
                assert_eq!(
                    whole.data(),
                    parts.data(),
                    "{transform:?}, scale {scale} on {output}"
                );
            }
        }
    }

    #[test]
    fn an_opaque_buffer_lands_as_drawing_it_over_leaves_it() {
        let mut buffer = Pixmap::new(6, 4).expect("buffer");
        for (index, pixel) in buffer.pixels_mut().iter_mut().enumerate() {
            let value = u8::try_from(index * 10).expect("small");
            *pixel = ColorU8::from_rgba(value, 255 - value, value / 2, 255).premultiply();
        }
        let mut under = Pixmap::new(12, 12).expect("canvas");
        under.fill(tiny_skia::Color::from_rgba8(10, 20, 30, 128));
        for transform in ALL {
            for (scale, output) in [(1, 1), (2, 2), (1, 2)] {
                let map = mapping(scale, transform);
                let draw = |opaque: bool| {
                    let mut canvas = under.clone();
                    for clip in [rect(0, 0, 5, 7), rect(5, 0, 7, 12), rect(0, 7, 5, 5)] {
                        map.draw(&mut canvas, &buffer, opaque, (1, 1), output, clip);
                    }
                    canvas
                };
                assert_eq!(
                    draw(true).data(),
                    draw(false).data(),
                    "{transform:?}, scale {scale} on {output}"
                );
            }
        }
    }
}
