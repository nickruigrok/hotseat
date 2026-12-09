//! The software compositor: draws the desktop, windows and chrome with
//! `tiny-skia` into one persistent RGBA frame, redrawing only damage.
//!
//! The taskbar, Start menu and switcher are frosted glass: the wallpaper
//! blurred and tinted once whenever it is drawn, so a redraw only copies
//! from it. Window and popup shadows are blurred once per corner radius
//! and scheme, and drawn as nine slices.

use tiny_skia::{
    ColorU8, FilterQuality, Paint, Pattern, Pixmap, PixmapPaint, PremultipliedColorU8, SpreadMode,
    Transform,
};

use hotseat_proto::{ColorScheme, Wallpaper, WindowControlsPosition};

use super::text::TextRenderer;
use super::theme::{Palette, ShellStyle};
use super::wm::{
    Hover, LauncherMenuLayout, PILL_ICON, PILL_ICON_GAP, PILL_PADDING, Placement, SHADOW_EXTENT,
    TITLEBAR_HEIGHT, TitleButton, Window, WindowManager,
};
use super::{to_f32, to_i32};
use crate::damage::Rect;
use crate::ui::draw::{
    self, BADGE, BODY, CAPTION, CAPTION_STRONG, HEADING, LabelCache, WHITE, pixmap_height,
    pixmap_width, with_alpha,
};
use crate::ui::wallpaper;

/// The Start menu's search placeholder and empty states.
const SEARCH_PLACEHOLDER: &str = "Search apps...";
const NO_MATCHES: &str = "No matching apps";
const NO_APPS: &str = "No apps installed";
/// The corner radius of the Start menu and the switcher, and of the
/// shadow baked for them.
const POPUP_RADIUS: u8 = 12;
/// The Start menu's apps' icon tiles' side.
const APP_ICON: i32 = 28;
/// The Hotseat mark inside the launcher button.
const LAUNCHER_BADGE: i32 = 22;
/// The box blur radius of the wide shadow and the tight one; each runs
/// three times, which is close to a Gaussian.
const WIDE_BLUR: usize = 12;
const TIGHT_BLUR: usize = 1;
/// The furthest a shadow falls below its frame.
const MAX_SHADOW_OFFSET: i32 = 10;
/// How far down a frame's specular rim fades.
const RIM_FADE: f32 = 48.0;
/// The glass tint over the blurred wallpaper, light and dark.
const GLASS_LIGHT: ColorU8 = ColorU8::from_rgba(246, 247, 249, 189);
const GLASS_DARK: ColorU8 = ColorU8::from_rgba(30, 30, 34, 184);

/// Draws the shell into a persistent premultiplied RGBA frame.
#[derive(Debug)]
pub struct ShellRenderer {
    frame: Pixmap,
    labels: LabelCache,
    /// The theme font `labels` was loaded for.
    font: Option<String>,
    /// Whether `labels` follows the theme's font; not when the caller chose
    /// it.
    themed: bool,
    /// The wallpaper drawn once for the screen, which damage copies from.
    wallpaper: Option<CachedWallpaper>,
    /// The shadows blurred once for the theme.
    shadows: Option<Shadows>,
}

/// A wallpaper drawn for one screen size and style, and the frosted glass
/// made from it.
#[derive(Debug)]
struct CachedWallpaper {
    key: (u32, u32, ColorScheme, Wallpaper),
    /// `None` only when the screen is too large to allocate twice.
    pixmap: Option<Pixmap>,
    /// The wallpaper blurred and tinted, which glass shows.
    frosted: Option<Pixmap>,
}

/// A blurred shadow of a square frame, drawn stretched as nine slices.
#[derive(Debug)]
struct Shadow {
    pixmap: Pixmap,
    /// Half the frame's side in the pixmap: the corners' slices reach
    /// this far into the frame.
    core: i32,
}

/// The shadows for one corner radius and scheme.
#[derive(Debug)]
struct Shadows {
    key: (u8, ColorScheme),
    focused: Option<Shadow>,
    unfocused: Option<Shadow>,
    popup: Option<Shadow>,
}

impl ShellRenderer {
    /// A renderer for `wm`'s screen with the theme's font, or `None` when
    /// the screen is too large to allocate.
    #[must_use]
    pub fn new(wm: &WindowManager) -> Option<Self> {
        let font = wm.style().font.clone();
        let text = TextRenderer::new(font.as_deref());
        Self::build(wm, text, true)
    }

    /// A renderer drawing labels with `text`, whatever the theme's font.
    #[must_use]
    pub fn with_text(wm: &WindowManager, text: TextRenderer) -> Option<Self> {
        Self::build(wm, text, false)
    }

    fn build(wm: &WindowManager, text: TextRenderer, themed: bool) -> Option<Self> {
        let (width, height) = wm.size();
        Some(Self {
            frame: Pixmap::new(u32::try_from(width).ok()?, u32::try_from(height).ok()?)?,
            labels: LabelCache::new(text),
            font: wm.style().font.clone(),
            themed,
            wallpaper: None,
            shadows: None,
        })
    }

    /// The current frame.
    #[must_use]
    pub const fn frame(&self) -> &Pixmap {
        &self.frame
    }

    /// Redraws `damage` from `wm`'s state. After a screen resize, it
    /// redraws everything.
    pub fn render(&mut self, wm: &WindowManager, damage: &[Rect]) {
        let (width, height) = wm.size();
        let screen = Rect::new_clamped(0, 0, width, height);
        let resized = Ok(self.frame.width()) != u32::try_from(width)
            || Ok(self.frame.height()) != u32::try_from(height);
        if resized {
            let Some(frame) = u32::try_from(width)
                .ok()
                .zip(u32::try_from(height).ok())
                .and_then(|(width, height)| Pixmap::new(width, height))
            else {
                return;
            };
            self.frame = frame;
        }
        if self.themed && self.font != wm.style().font {
            self.font.clone_from(&wm.style().font);
            self.labels
                .set_renderer(TextRenderer::new(self.font.as_deref()));
        }
        let wallpaper = self.wallpaper(wm.style());
        let shadows = self.shadows(wm.style());
        let full = [screen];
        let rects = if resized { &full[..] } else { damage };
        for rect in rects.iter().filter_map(|rect| rect.intersect(screen)) {
            let Some(mut canvas) = Canvas::new(rect, wallpaper.frosted.as_ref()) else {
                continue;
            };
            draw_scene(&mut canvas, wm, &wallpaper, &shadows, &mut self.labels);
            canvas.copy_into(&mut self.frame);
        }
        self.wallpaper = Some(wallpaper);
        self.shadows = Some(shadows);
    }

    /// The wallpaper for the frame's size and `style`, drawn and frosted
    /// again only when either changed.
    fn wallpaper(&mut self, style: &ShellStyle) -> CachedWallpaper {
        let key = (
            self.frame.width(),
            self.frame.height(),
            style.scheme,
            style.wallpaper.clone(),
        );
        match self.wallpaper.take() {
            Some(cached) if cached.key == key => cached,
            _ => {
                let pixmap = wallpaper::render(&key.3, key.0, key.1, key.2);
                let frosted = pixmap
                    .as_ref()
                    .and_then(|pixmap| frost(pixmap, key.2 == ColorScheme::Dark));
                CachedWallpaper {
                    key,
                    pixmap,
                    frosted,
                }
            }
        }
    }

    /// The shadows for `style`'s corner radius and scheme, blurred again
    /// only when either changed.
    fn shadows(&mut self, style: &ShellStyle) -> Shadows {
        let key = (style.radius, style.scheme);
        match self.shadows.take() {
            Some(cached) if cached.key == key => cached,
            _ => {
                let dark = style.scheme == ColorScheme::Dark;
                let (wide, tight, rest) = if dark {
                    (0.5, 0.35, 0.3)
                } else {
                    (0.2, 0.1, 0.11)
                };
                let focused = [(10, WIDE_BLUR, wide), (1, TIGHT_BLUR, tight)];
                Shadows {
                    key,
                    focused: bake_shadow(style.radius, &focused),
                    unfocused: bake_shadow(style.radius, &[(5, WIDE_BLUR, rest)]),
                    popup: bake_shadow(POPUP_RADIUS, &focused),
                }
            }
        }
    }
}

/// `wallpaper` blurred into frosted glass: halved four times, smoothly
/// stretched back, tinted, and dithered by one level so the stretched
/// gradients never band.
fn frost(wallpaper: &Pixmap, dark: bool) -> Option<Pixmap> {
    let resample = |image: &Pixmap, width: u32, height: u32, quality: FilterQuality| {
        let mut scaled = Pixmap::new(width.max(1), height.max(1))?;
        let paint = PixmapPaint {
            quality,
            ..PixmapPaint::default()
        };
        let transform = Transform::from_scale(
            image_side(scaled.width()) / image_side(image.width()),
            image_side(scaled.height()) / image_side(image.height()),
        );
        scaled.draw_pixmap(0, 0, image.as_ref(), &paint, transform, None);
        Some(scaled)
    };
    let half = |image: &Pixmap| {
        resample(
            image,
            image.width() / 2,
            image.height() / 2,
            FilterQuality::Bilinear,
        )
    };
    let small = half(&half(&half(&half(wallpaper)?)?)?)?;
    let mut frosted = resample(
        &small,
        wallpaper.width(),
        wallpaper.height(),
        FilterQuality::Bicubic,
    )?;
    let tint = if dark { GLASS_DARK } else { GLASS_LIGHT };
    let screen = Rect::new_clamped(0, 0, pixmap_width(&frosted), pixmap_height(&frosted));
    draw::fill_rect(&mut frosted, screen, tint, Transform::identity());
    let width = usize::try_from(frosted.width()).ok()?;
    for (index, pixel) in frosted.pixels_mut().iter_mut().enumerate() {
        let (x, y) = (index % width, index / width);
        let hash = (u32::try_from(x).unwrap_or(0).wrapping_mul(0x9E37_79B9)
            ^ u32::try_from(y).unwrap_or(0).wrapping_mul(0x85EB_CA6B))
        .wrapping_mul(0xC2B2_AE35);
        let alpha = pixel.alpha();
        let nudge = |channel: u8| match hash >> 30 {
            0 => channel.saturating_sub(1),
            1 => channel.saturating_add(1).min(alpha),
            _ => channel,
        };
        if let Some(dithered) = PremultipliedColorU8::from_rgba(
            nudge(pixel.red()),
            nudge(pixel.green()),
            nudge(pixel.blue()),
            alpha,
        ) {
            *pixel = dithered;
        }
    }
    Some(frosted)
}

/// The shadow of a square frame with corner `radius`, from `layers` of
/// `(offset down, blur radius, opacity)`, cut off at [`SHADOW_EXTENT`].
/// The frame is large enough that its middle row and column are never
/// reached by a corner's blur, so they stretch to any frame size.
fn bake_shadow(radius: u8, layers: &[(i32, usize, f32)]) -> Option<Shadow> {
    let core = i32::from(radius) + SHADOW_EXTENT + MAX_SHADOW_OFFSET;
    let frame = 2 * core + 1;
    let side = frame + 2 * SHADOW_EXTENT;
    let pixels = usize::try_from(side).ok()?;
    let mut total = vec![0.0_f32; pixels * pixels];
    for &(offset, blur, opacity) in layers {
        let mut mask = Pixmap::new(u32::try_from(side).ok()?, u32::try_from(side).ok()?)?;
        let shape = Rect::new_clamped(SHADOW_EXTENT, SHADOW_EXTENT + offset, frame, frame);
        let corner = f32::from(radius);
        draw::fill_rounded(
            &mut mask,
            shape,
            [corner; 4],
            draw::rgb(0, 0, 0),
            Transform::identity(),
        );
        let mut layer: Vec<f32> = mask
            .pixels()
            .iter()
            .map(|pixel| f32::from(pixel.alpha()) / 255.0)
            .collect();
        for _ in 0..3 {
            box_blur(&mut layer, pixels, blur);
        }
        for (total, value) in total.iter_mut().zip(layer) {
            *total += value * opacity * (1.0 - *total);
        }
    }
    let mut pixmap = Pixmap::new(u32::try_from(side).ok()?, u32::try_from(side).ok()?)?;
    for (pixel, alpha) in pixmap.pixels_mut().iter_mut().zip(total) {
        *pixel = PremultipliedColorU8::from_rgba(0, 0, 0, super::to_u8(alpha * 255.0))?;
    }
    Some(Shadow { pixmap, core })
}

/// One box blur pass over a `side` by `side` square of values, `radius`
/// pixels each way, rows then columns; outside the square is empty.
fn box_blur(values: &mut [f32], side: usize, radius: usize) {
    let window = f32::from(u16::try_from(2 * radius + 1).unwrap_or(u16::MAX));
    let mut line = vec![0.0_f32; side];
    for columns in [false, true] {
        for outer in 0..side {
            let at = |inner: usize| {
                if columns {
                    inner * side + outer
                } else {
                    outer * side + inner
                }
            };
            for (inner, slot) in line.iter_mut().enumerate() {
                *slot = values.get(at(inner)).copied().unwrap_or(0.0);
            }
            let mut sum: f32 = line.iter().take(radius + 1).sum();
            for inner in 0..side {
                if let Some(value) = values.get_mut(at(inner)) {
                    *value = sum / window;
                }
                sum += line.get(inner + radius + 1).copied().unwrap_or(0.0);
                sum -= inner
                    .checked_sub(radius)
                    .and_then(|gone| line.get(gone))
                    .copied()
                    .unwrap_or(0.0);
            }
        }
    }
}

/// A damaged rectangle being drawn: a pixmap of its size, with drawing in
/// screen coordinates shifted onto it.
struct Canvas<'a> {
    pixmap: Pixmap,
    area: Rect,
    transform: Transform,
    /// The frosted wallpaper glass shows, in screen coordinates.
    frosted: Option<&'a Pixmap>,
}

impl<'a> Canvas<'a> {
    fn new(area: Rect, frosted: Option<&'a Pixmap>) -> Option<Self> {
        Some(Self {
            pixmap: Pixmap::new(
                u32::try_from(area.width()).ok()?,
                u32::try_from(area.height()).ok()?,
            )?,
            area,
            transform: Transform::from_translate(-to_f32(area.x()), -to_f32(area.y())),
            frosted,
        })
    }

    fn visible(&self, rect: Rect) -> bool {
        rect.intersect(self.area).is_some()
    }

    fn fill_rect(&mut self, rect: Rect, color: ColorU8) {
        self.fill_round(rect, [0.0; 4], color);
    }

    fn fill_round(&mut self, rect: Rect, radii: [f32; 4], color: ColorU8) {
        if self.visible(rect) {
            draw::fill_rounded(&mut self.pixmap, rect, radii, color, self.transform);
        }
    }

    /// A `width` pixel line just inside `rect`.
    fn outline(&mut self, rect: Rect, radii: [f32; 4], width: f32, color: ColorU8) {
        if self.visible(rect.outset(1)) {
            draw::stroke_rounded(&mut self.pixmap, rect, radii, width, color, self.transform);
        }
    }

    fn circle(&mut self, center: (f32, f32), radius: f32, color: ColorU8) {
        draw::fill_circle(&mut self.pixmap, center, radius, color, self.transform);
    }

    fn line(&mut self, from: (f32, f32), to: (f32, f32), width: f32, color: ColorU8) {
        draw::line(&mut self.pixmap, [from, to], width, color, self.transform);
    }

    /// Draws `image` with its top-left corner at `x`, `y` on the screen.
    fn image(&mut self, image: &Pixmap, x: i32, y: i32) {
        draw::blit(
            &mut self.pixmap,
            image,
            x - self.area.x(),
            y - self.area.y(),
        );
    }

    /// Draws a label with its capital letters centered on `center_y`.
    fn label_centered(&mut self, label: &Pixmap, x: i32, center_y: i32) {
        self.image(label, x, center_y - pixmap_height(label) / 2);
    }

    /// Frosted glass filling `rect` with corner `radii`; `fallback` when
    /// there is no wallpaper to frost.
    fn glass(&mut self, rect: Rect, radii: [f32; 4], fallback: ColorU8) {
        if !self.visible(rect) {
            return;
        }
        let Some(frosted) = self.frosted else {
            return self.fill_round(rect, radii, fallback);
        };
        let paint = Paint {
            shader: Pattern::new(
                frosted.as_ref(),
                SpreadMode::Pad,
                FilterQuality::Nearest,
                1.0,
                Transform::identity(),
            ),
            ..Paint::default()
        };
        if let Some(path) = draw::rounded_rect_path(rect, radii, 0.0) {
            self.pixmap.fill_path(
                &path,
                &paint,
                tiny_skia::FillRule::Winding,
                self.transform,
                None,
            );
        }
    }

    /// `shadow` around `frame`, its middle slices stretched to fit.
    fn shadow(&mut self, shadow: Option<&Shadow>, frame: Rect) {
        let Some(shadow) = shadow.filter(|_| self.visible(frame.outset(SHADOW_EXTENT))) else {
            return;
        };
        let (pad, core) = (SHADOW_EXTENT, shadow.core);
        let side = pixmap_width(&shadow.pixmap);
        // Per axis, each slice as (source start, source length, target
        // start, target length); a frame smaller than the baked one shows
        // its corners cut at its middle.
        let slices = |start: i32, length: i32| {
            let near = (pad + core).min(pad + length / 2);
            let far = (pad + core).min(pad + length - length / 2);
            let total = length + 2 * pad;
            [
                (0, near, start - pad, near),
                (pad + core, 1, start - pad + near, total - near - far),
                (side - far, far, start - pad + total - far, far),
            ]
        };
        for (source_x, source_width, x, width) in slices(frame.x(), frame.width()) {
            for (source_y, source_height, y, height) in slices(frame.y(), frame.height()) {
                let Some(target) = Rect::new(x, y, width, height).filter(|&t| self.visible(t))
                else {
                    continue;
                };
                let scale_x = to_f32(width) / to_f32(source_width.max(1));
                let scale_y = to_f32(height) / to_f32(source_height.max(1));
                let paint = Paint {
                    shader: Pattern::new(
                        shadow.pixmap.as_ref(),
                        SpreadMode::Pad,
                        FilterQuality::Nearest,
                        1.0,
                        Transform::from_row(
                            scale_x,
                            0.0,
                            0.0,
                            scale_y,
                            to_f32(x) - to_f32(source_x) * scale_x,
                            to_f32(y) - to_f32(source_y) * scale_y,
                        ),
                    ),
                    ..Paint::default()
                };
                if let Some(path) = draw::rounded_rect_path(target, [0.0; 4], 0.0) {
                    self.pixmap.fill_path(
                        &path,
                        &paint,
                        tiny_skia::FillRule::Winding,
                        self.transform,
                        None,
                    );
                }
            }
        }
    }

    /// A frame's restrained glass edge: a dark hairline outside, and just
    /// inside it a light rim, brightest along the top.
    fn edges(&mut self, rect: Rect, radii: [f32; 4], dark: bool) {
        if !self.visible(rect.outset(1)) {
            return;
        }
        let (border, top, bottom) = if dark {
            (
                ColorU8::from_rgba(0, 0, 0, 166),
                with_alpha(WHITE, 31),
                with_alpha(WHITE, 10),
            )
        } else {
            (
                ColorU8::from_rgba(0, 0, 0, 31),
                with_alpha(WHITE, 179),
                with_alpha(WHITE, 0),
            )
        };
        self.outline(rect, radii, 1.0, border);
        let from = to_f32(rect.y()) + 1.0;
        if let Some(path) = draw::rounded_rect_path(rect, radii, 1.5)
            && let Some(shader) = draw::vertical_gradient(from, from + RIM_FADE, top, bottom)
        {
            draw::paint_path(&mut self.pixmap, &path, shader, Some(1.0), self.transform);
        }
    }

    /// Draws `image` scaled by `scale` from `origin`, clipped to `clip`
    /// with corner `radii` and to the whole pixels the scaled image covers,
    /// so its edges never smear past it. A corner the image doesn't reach
    /// stays square.
    fn image_in(
        &mut self,
        image: &Pixmap,
        origin: (i32, i32),
        scale: f32,
        clip: Rect,
        radii: [f32; 4],
    ) {
        let scaled = |pixels: u32| to_i32(image_side(pixels) * scale);
        let Some(drawn) = Rect::new(
            origin.0,
            origin.1,
            scaled(image.width()),
            scaled(image.height()),
        )
        .and_then(|drawn| drawn.intersect(clip))
        .filter(|&drawn| self.visible(drawn)) else {
            return;
        };
        let (left, top) = (drawn.x() == clip.x(), drawn.y() == clip.y());
        let (right, bottom) = (
            drawn.right() == clip.right(),
            drawn.bottom() == clip.bottom(),
        );
        let keep = |reaches: bool, radius: f32| if reaches { radius } else { 0.0 };
        let radii = [
            keep(left && top, radii[0]),
            keep(right && top, radii[1]),
            keep(right && bottom, radii[2]),
            keep(left && bottom, radii[3]),
        ];
        let quality = if (scale - 1.0).abs() < f32::EPSILON {
            FilterQuality::Nearest
        } else {
            FilterQuality::Bilinear
        };
        let paint = Paint {
            shader: Pattern::new(
                image.as_ref(),
                SpreadMode::Pad,
                quality,
                1.0,
                Transform::from_row(scale, 0.0, 0.0, scale, to_f32(origin.0), to_f32(origin.1)),
            ),
            anti_alias: radii.iter().any(|&radius| radius > 0.0),
            ..Paint::default()
        };
        if let Some(path) = draw::rounded_rect_path(drawn, radii, 0.0) {
            self.pixmap.fill_path(
                &path,
                &paint,
                tiny_skia::FillRule::Winding,
                self.transform,
                None,
            );
        }
    }

    /// Writes the drawn rectangle into `frame`, which holds the screen.
    fn copy_into(&self, frame: &mut Pixmap) {
        let (Ok(frame_width), Ok(x), Ok(y), Ok(width)) = (
            usize::try_from(frame.width()),
            usize::try_from(self.area.x()),
            usize::try_from(self.area.y()),
            usize::try_from(self.area.width()),
        ) else {
            return;
        };
        let row_bytes = width * 4;
        let data = frame.data_mut();
        for (row, source) in self.pixmap.data().chunks_exact(row_bytes).enumerate() {
            let start = ((y + row) * frame_width + x) * 4;
            if let Some(target) = data.get_mut(start..start + row_bytes) {
                target.copy_from_slice(source);
            }
        }
    }
}

fn draw_scene(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    wallpaper: &CachedWallpaper,
    shadows: &Shadows,
    labels: &mut LabelCache,
) {
    let palette = wm.style().palette;
    if let Some(wallpaper) = &wallpaper.pixmap {
        draw::copy(
            &mut canvas.pixmap,
            wallpaper,
            -canvas.area.x(),
            -canvas.area.y(),
        );
    }

    if wm.is_borderless() {
        if let Some(window) = wm.visible_windows().last() {
            draw_client(canvas, wm, window, 0.0);
        }
        draw_overlays(canvas, wm);
        return;
    }

    let windows: Vec<&Window> = wm.visible_windows().collect();
    let focused = wm.focused();
    for (index, window) in windows.iter().enumerate() {
        // The snap preview sits under the window being dragged, which is
        // always the top one.
        if index + 1 == windows.len()
            && let Some(preview) = wm.snap_preview()
            && let Some(inner) = Rect::new(
                preview.x() + 8,
                preview.y() + 8,
                preview.width() - 16,
                preview.height() - 16,
            )
        {
            canvas.fill_round(inner, [12.0; 4], with_alpha(palette.accent, 56));
            canvas.outline(inner, [12.0; 4], 1.0, with_alpha(palette.accent, 160));
        }
        let focused = Some(window.id()) == focused;
        let shadow = if focused {
            shadows.focused.as_ref()
        } else {
            shadows.unfocused.as_ref()
        };
        draw_window(canvas, wm, window, focused, shadow, labels);
    }
    draw_taskbar(canvas, wm, labels);
    draw_overlays(canvas, wm);
    draw_launcher_menu(canvas, wm, shadows.popup.as_ref(), labels);
    draw_switcher(canvas, wm, shadows.popup.as_ref(), labels);
}

/// Apps' menus and tooltips, unframed where they placed them.
fn draw_overlays(canvas: &mut Canvas<'_>, wm: &WindowManager) {
    for overlay in wm.overlays() {
        let rect = overlay.rect();
        if let Some(buffer) = overlay.buffer() {
            canvas.image_in(buffer, (rect.x(), rect.y()), 1.0, rect, [0.0; 4]);
        }
    }
}

fn draw_window(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    window: &Window,
    focused: bool,
    shadow: Option<&Shadow>,
    labels: &mut LabelCache,
) {
    let rect = window.rect();
    if !canvas.visible(rect.outset(SHADOW_EXTENT)) {
        return;
    }
    let style = wm.style();
    let palette = style.palette;
    let floating = window.placement() == Placement::Normal;
    let radius = if floating {
        f32::from(style.radius)
    } else {
        0.0
    };
    if floating {
        canvas.shadow(shadow, rect);
    }
    canvas.fill_round(rect, [radius; 4], palette.window);
    draw_client(canvas, wm, window, radius);
    // The titlebar is the base surface, like a sidebar: no line under it.
    let bar = Rect::new_clamped(rect.x(), rect.y(), rect.width(), TITLEBAR_HEIGHT);
    canvas.fill_round(bar, [radius, radius, 0.0, 0.0], palette.surface);
    canvas.edges(rect, [radius; 4], palette.dark);

    let ink =
        |strong: u8, faint: u8| with_alpha(palette.text, if focused { strong } else { faint });
    let area = wm.title_area(rect);
    if canvas.visible(area)
        && let Some(title) = labels.get(window.title(), HEADING, ink(230, 115), area.width())
    {
        let x = if style.window_controls == WindowControlsPosition::Left {
            area.x() + (area.width() - pixmap_width(title)) / 2
        } else {
            area.x()
        };
        canvas.label_centered(title, x, area.y() + TITLEBAR_HEIGHT / 2);
    }

    for (button, area) in wm.title_buttons(rect).into_iter().flatten() {
        if !canvas.visible(area) {
            continue;
        }
        let hovered = wm.hover() == Some(Hover::Button(window.id(), button));
        let pressed = wm.pressed() == Some((window.id(), button));
        let close = button == TitleButton::Close;
        let background = match (close, hovered || pressed) {
            (true, true) => Some(palette.close),
            (false, true) if pressed => Some(palette.pressed),
            (false, true) => Some(palette.hover),
            (_, false) => None,
        };
        if let Some(background) = background {
            canvas.fill_round(area, [6.0; 4], background);
        }
        let glyph = if close && (hovered || pressed) {
            WHITE
        } else {
            ink(204, 115)
        };
        draw_glyph(canvas, button, area, floating, glyph);
    }
}

/// Crisp 10 px minimize, maximize or restore, and close glyphs, their
/// strokes on half pixels.
fn draw_glyph(
    canvas: &mut Canvas<'_>,
    button: TitleButton,
    area: Rect,
    floating: bool,
    color: ColorU8,
) {
    let (left, top) = (
        area.x() + area.width() / 2 - 5,
        area.y() + area.height() / 2 - 5,
    );
    let (x, y) = (to_f32(left), to_f32(top));
    match button {
        TitleButton::Minimize => canvas.line((x, y + 5.5), (x + 10.0, y + 5.5), 1.0, color),
        TitleButton::Maximize if floating => {
            canvas.outline(Rect::new_clamped(left, top, 10, 10), [2.0; 4], 1.0, color);
        }
        TitleButton::Maximize => {
            // Restore: a 7 by 7 square in front of another.
            canvas.outline(Rect::new_clamped(left, top + 2, 8, 8), [2.0; 4], 1.0, color);
            let mut back = tiny_skia::PathBuilder::new();
            back.move_to(x + 2.5, y + 2.0);
            back.line_to(x + 2.5, y + 0.5);
            back.line_to(x + 9.5, y + 0.5);
            back.line_to(x + 9.5, y + 7.5);
            back.line_to(x + 8.0, y + 7.5);
            if let Some(back) = back.finish() {
                draw::stroke_path(&mut canvas.pixmap, &back, 1.0, color, canvas.transform);
            }
        }
        TitleButton::Close => {
            canvas.line((x + 0.5, y + 0.5), (x + 9.5, y + 9.5), 1.2, color);
            canvas.line((x + 9.5, y + 0.5), (x + 0.5, y + 9.5), 1.2, color);
        }
    }
}

/// The app's pixels, clipped to its client area: all of it but the bottom
/// `radius` rows plainly, and those clipped to the frame's round corners.
fn draw_client(canvas: &mut Canvas<'_>, wm: &WindowManager, window: &Window, radius: f32) {
    let client = wm.client_rect(window);
    if wm.is_borderless() {
        canvas.fill_rect(client, wm.style().palette.window);
    }
    let Some(buffer) = window.buffer() else {
        return;
    };
    let origin = (client.x(), client.y());
    let corner = to_i32(radius.ceil()).min(client.height());
    if let Some(body) = Rect::new(
        client.x(),
        client.y(),
        client.width(),
        client.height() - corner,
    ) {
        canvas.image_in(buffer, origin, 1.0, body, [0.0; 4]);
    }
    if let Some(foot) = Rect::new(client.x(), client.bottom() - corner, client.width(), corner) {
        canvas.image_in(buffer, origin, 1.0, foot, [0.0, 0.0, radius, radius]);
    }
}

fn draw_taskbar(canvas: &mut Canvas<'_>, wm: &WindowManager, labels: &mut LabelCache) {
    let Some(layout) = wm.taskbar_layout() else {
        return;
    };
    if !canvas.visible(layout.bar) {
        return;
    }
    let palette = wm.style().palette;
    let bar = layout.bar;
    canvas.glass(bar, [0.0; 4], palette.surface);
    // A crisp edge toward the desktop: a shade, then a highlight.
    let (shade, shine) = if palette.dark {
        (ColorU8::from_rgba(0, 0, 0, 102), with_alpha(WHITE, 18))
    } else {
        (ColorU8::from_rgba(0, 0, 0, 18), with_alpha(WHITE, 153))
    };
    let (shade_y, shine_y) = if bar.y() == 0 {
        (bar.bottom() - 1, bar.bottom() - 2)
    } else {
        (bar.y(), bar.y() + 1)
    };
    canvas.fill_rect(Rect::new_clamped(bar.x(), shade_y, bar.width(), 1), shade);
    canvas.fill_rect(Rect::new_clamped(bar.x(), shine_y, bar.width(), 1), shine);

    let launcher = layout.launcher;
    if wm.launcher_menu().is_some() {
        canvas.fill_round(launcher, [8.0; 4], palette.pressed);
    } else if wm.hover() == Some(Hover::Launcher) {
        canvas.fill_round(launcher, [8.0; 4], palette.hover);
    }
    let inset = (launcher.width() - LAUNCHER_BADGE) / 2;
    let badge = Rect::new_clamped(
        launcher.x() + inset,
        launcher.y() + inset,
        LAUNCHER_BADGE,
        LAUNCHER_BADGE,
    );
    if canvas.visible(badge) {
        draw::hotseat_mark(
            &mut canvas.pixmap,
            badge,
            6.0,
            palette.accent,
            canvas.transform,
        );
    }

    let focused = wm.focused();
    for &(id, pill) in &layout.pills {
        let Some(window) = wm.window(id) else {
            continue;
        };
        if canvas.visible(pill) {
            draw_pill(canvas, wm, window, pill, focused == Some(id), labels);
        }
    }

    if let Some(status) = layout.status
        && wm.hover() == Some(Hover::Status)
    {
        canvas.fill_round(status, [8.0; 4], palette.hover);
    }
    if let Some(dot) = layout.mode_dot {
        let center = (
            to_f32(dot.x()) + to_f32(dot.width()) / 2.0,
            to_f32(dot.y()) + to_f32(dot.height()) / 2.0,
        );
        let color = palette.mode_color(wm.mode());
        canvas.circle(center, 6.0, with_alpha(color, 64));
        canvas.circle(center, 4.0, color);
    }
    if let Some(clock) = layout.clock
        && let Some(label) = labels.get(
            wm.clock(),
            CAPTION_STRONG.tabular(),
            with_alpha(palette.text, 230),
            clock.width(),
        )
    {
        let x = clock.x() + (clock.width() - pixmap_width(label)) / 2;
        canvas.label_centered(label, x, clock.y() + clock.height() / 2);
    }
}

/// A window's taskbar pill: its app tile and title, raised when `active`,
/// lit when hovered, and marked underneath while it runs.
fn draw_pill(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    window: &Window,
    pill: Rect,
    active: bool,
    labels: &mut LabelCache,
) {
    let palette = wm.style().palette;
    if active {
        let (fill, edge) = if palette.dark {
            (with_alpha(WHITE, 23), with_alpha(WHITE, 18))
        } else {
            (with_alpha(WHITE, 166), ColorU8::from_rgba(0, 0, 0, 15))
        };
        canvas.fill_round(pill, [8.0; 4], fill);
        canvas.outline(pill, [8.0; 4], 1.0, edge);
    } else if wm.hover() == Some(Hover::Pill(window.id())) {
        canvas.fill_round(pill, [8.0; 4], palette.hover);
    }
    let center_y = pill.y() + pill.height() / 2;
    let tile = Rect::new_clamped(
        pill.x() + PILL_PADDING,
        center_y - PILL_ICON / 2,
        PILL_ICON,
        PILL_ICON,
    );
    draw::accent_tile(
        &mut canvas.pixmap,
        tile,
        5.0,
        palette.accent,
        canvas.transform,
    );
    let initial: String = window
        .title()
        .chars()
        .take(1)
        .flat_map(char::to_uppercase)
        .collect();
    if let Some(label) = labels.get(&initial, BADGE, palette.on_accent, PILL_ICON) {
        let x = tile.x() + (PILL_ICON - pixmap_width(label)) / 2;
        canvas.label_centered(label, x, center_y);
    }
    let (style, color) = match (active, window.is_minimized()) {
        (true, _) => (CAPTION_STRONG, palette.text),
        (false, true) => (CAPTION, palette.text_muted),
        (false, false) => (CAPTION, palette.text),
    };
    let text_x = tile.right() + PILL_ICON_GAP;
    if let Some(label) = labels.get(
        window.title(),
        style,
        color,
        pill.right() - PILL_PADDING - text_x,
    ) {
        canvas.label_centered(label, text_x, center_y);
    }
    let indicator = match (active, window.is_minimized()) {
        (true, _) => Some((14, palette.accent)),
        (false, false) => Some((5, with_alpha(palette.text, 89))),
        (false, true) => None,
    };
    if let Some((width, color)) = indicator {
        let mark = Rect::new_clamped(
            pill.x() + (pill.width() - width) / 2,
            pill.bottom() - 2 - 3,
            width,
            3,
        );
        canvas.fill_round(mark, [1.5; 4], color);
    }
}

/// A popup card of frosted glass: the Start menu and the switcher.
fn draw_popup(canvas: &mut Canvas<'_>, palette: &Palette, card: Rect, shadow: Option<&Shadow>) {
    let radii = [f32::from(POPUP_RADIUS); 4];
    canvas.shadow(shadow, card);
    canvas.glass(card, radii, palette.surface);
    canvas.edges(card, radii, palette.dark);
}

/// The open Start menu: a card over everything but the switcher, with the
/// search box on top and the matching apps under it.
fn draw_launcher_menu(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    shadow: Option<&Shadow>,
    labels: &mut LabelCache,
) {
    let (Some(menu), Some(layout)) = (wm.launcher_menu(), wm.launcher_menu_layout()) else {
        return;
    };
    let card = layout.card;
    if !canvas.visible(card.outset(SHADOW_EXTENT)) {
        return;
    }
    draw_popup(canvas, &wm.style().palette, card, shadow);
    draw_menu_search(canvas, wm, &menu.query, layout.search, labels);
    draw_menu_apps(canvas, wm, &layout, labels);
}

/// The search box: a magnifier, then what was typed and the caret, or the
/// placeholder.
fn draw_menu_search(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    query: &str,
    search: Rect,
    labels: &mut LabelCache,
) {
    if !canvas.visible(search) {
        return;
    }
    let palette = wm.style().palette;
    canvas.fill_round(search, [8.0; 4], palette.card);
    canvas.outline(search, [8.0; 4], 1.0, with_alpha(palette.accent, 160));
    let middle = to_f32(search.y()) + to_f32(search.height()) / 2.0;
    let lens = to_f32(search.x() + 18);
    draw::stroke_circle(
        &mut canvas.pixmap,
        (lens - 1.5, middle - 1.5),
        5.0,
        1.5,
        palette.text_muted,
        canvas.transform,
    );
    canvas.line(
        (lens + 2.0, middle + 2.0),
        (lens + 6.0, middle + 6.0),
        1.5,
        palette.text_muted,
    );
    let text_x = search.x() + 34;
    let room = search.right() - 10 - text_x;
    let (text, color) = if query.is_empty() {
        (SEARCH_PLACEHOLDER, palette.text_muted)
    } else {
        (query, palette.text)
    };
    let center_y = search.y() + search.height() / 2;
    let typed = labels.get(text, BODY, color, room).map(|label| {
        canvas.label_centered(label, text_x, center_y);
        pixmap_width(label)
    });
    let caret_x = if query.is_empty() {
        text_x
    } else {
        text_x + typed.unwrap_or(0) + 1
    };
    let caret_height = 16;
    canvas.fill_rect(
        Rect::new_clamped(
            caret_x.min(search.right() - 10),
            center_y - caret_height / 2,
            1,
            caret_height,
        ),
        palette.text,
    );
}

/// The matching apps, the highlighted one pressed and the hovered one
/// lit, or why there are none.
fn draw_menu_apps(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    layout: &LauncherMenuLayout,
    labels: &mut LabelCache,
) {
    let palette = wm.style().palette;
    let Some(menu) = wm.launcher_menu() else {
        return;
    };
    let matches = menu.matches();
    if matches.is_empty() {
        let empty = if wm.apps().is_empty() {
            NO_APPS
        } else {
            NO_MATCHES
        };
        let list = layout.list;
        if canvas.visible(list)
            && let Some(label) = labels.get(empty, CAPTION, palette.text_muted, list.width())
        {
            let x = list.x() + (list.width() - pixmap_width(label)) / 2;
            canvas.label_centered(label, x, list.y() + list.height() / 2);
        }
        return;
    }
    for (index, row) in layout.rows() {
        let Some((app_index, app)) = matches
            .get(index)
            .and_then(|&app| Some((app, wm.apps().get(app)?)))
        else {
            continue;
        };
        if !canvas.visible(row) {
            continue;
        }
        if menu.selected == index {
            canvas.fill_round(row, [8.0; 4], palette.pressed);
        } else if menu.hovered == Some(index) {
            canvas.fill_round(row, [8.0; 4], palette.hover);
        }
        let center_y = row.y() + row.height() / 2;
        let icon = Rect::new_clamped(row.x() + 8, center_y - APP_ICON / 2, APP_ICON, APP_ICON);
        draw::accent_tile(
            &mut canvas.pixmap,
            icon,
            8.0,
            palette.accent,
            canvas.transform,
        );
        let initial = wm.app_initial(app_index);
        if let Some(label) = labels.get(initial, HEADING, palette.on_accent, APP_ICON) {
            let x = icon.x() + (APP_ICON - pixmap_width(label)) / 2;
            canvas.label_centered(label, x, center_y);
        }
        let text_x = icon.right() + 10;
        let room = row.right() - 8 - text_x;
        let comment = app.comment.as_deref().and_then(|comment| {
            labels
                .get(comment, CAPTION, palette.text_muted, room)
                .cloned()
        });
        // With a description, the name sits above it, both centered as a
        // pair; alone, it is centered in the row.
        let name_y = if comment.is_some() {
            center_y - 7
        } else {
            center_y
        };
        if let Some(name) = labels.get(&app.name, BODY, palette.text, room) {
            canvas.label_centered(name, text_x, name_y);
        }
        if let Some(comment) = comment {
            canvas.label_centered(&comment, text_x, center_y + 8);
        }
    }
}

fn draw_switcher(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    shadow: Option<&Shadow>,
    labels: &mut LabelCache,
) {
    let (Some(switcher), Some((card, tiles))) = (wm.switcher(), wm.switcher_layout()) else {
        return;
    };
    if !canvas.visible(card.outset(SHADOW_EXTENT)) {
        return;
    }
    let palette = wm.style().palette;
    draw_popup(canvas, &palette, card, shadow);

    for (index, (id, tile)) in tiles.iter().enumerate() {
        let Some(window) = wm.window(*id) else {
            continue;
        };
        if index == switcher.selected {
            canvas.fill_round(*tile, [8.0; 4], palette.hover);
            canvas.outline(*tile, [8.0; 4], 2.0, palette.accent);
        }
        let padding = 8;
        if let Some(label) = labels.get(
            window.title(),
            CAPTION,
            palette.text,
            tile.width() - 2 * padding,
        ) {
            canvas.label_centered(label, tile.x() + padding, tile.y() + 16);
        }
        let preview = Rect::new_clamped(
            tile.x() + padding,
            tile.y() + 32,
            tile.width() - 2 * padding,
            tile.height() - 32 - padding,
        );
        canvas.fill_round(preview, [6.0; 4], palette.window);
        if let Some(buffer) = window.buffer() {
            let scale = (to_f32(preview.width()) / image_side(buffer.width()))
                .min(to_f32(preview.height()) / image_side(buffer.height()));
            canvas.image_in(buffer, (preview.x(), preview.y()), scale, preview, [6.0; 4]);
        }
    }
}

fn image_side(pixels: u32) -> f32 {
    to_f32(i32::try_from(pixels).unwrap_or(i32::MAX).max(1))
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use hotseat_proto::{ColorScheme, InputEvent, MouseButton, SeatMode, Theme};
    use tiny_skia::PremultipliedColorU8;

    use super::*;

    fn renderer(wm: &WindowManager) -> ShellRenderer {
        ShellRenderer::with_text(wm, TextRenderer::bitmap()).expect("renderer")
    }

    fn pixel(frame: &Pixmap, x: i32, y: i32) -> PremultipliedColorU8 {
        frame
            .pixel(u32::try_from(x).expect("x"), u32::try_from(y).expect("y"))
            .expect("pixel on screen")
    }

    fn solid_buffer(width: u32, height: u32, color: ColorU8) -> Pixmap {
        let mut buffer = Pixmap::new(width, height).expect("buffer");
        buffer.fill(tiny_skia::Color::from_rgba8(
            color.red(),
            color.green(),
            color.blue(),
            color.alpha(),
        ));
        buffer
    }

    #[test]
    fn draws_wallpaper_chrome_taskbar_and_the_clipped_client() {
        let mut wm = WindowManager::new(1024, 768, Theme::default(), SeatMode::Agent);
        let id = wm.add_window("Inbox");
        let window = wm.window(id).expect("window");
        let client = wm.client_rect(window);
        let red = ColorU8::from_rgba(220, 20, 20, 255);
        // Larger than the client area: the rest must not spill out.
        wm.commit_client_buffer(id, solid_buffer(2000, 2000, red), &[]);
        wm.set_clock("09:41");
        let mut renderer = renderer(&wm);
        let damage = wm.take_damage();
        renderer.render(&wm, &damage);

        let frame = renderer.frame();
        let palette = wm.style().palette;
        let wallpaper = wallpaper::render(&wm.style().wallpaper, 1024, 768, ColorScheme::Light)
            .expect("wallpaper");
        assert_eq!(pixel(frame, 1000, 5), pixel(&wallpaper, 1000, 5));
        // The launcher is the Hotseat mark: white dots on the accent.
        let launcher = wm.taskbar_layout().expect("taskbar").launcher;
        let (middle_x, middle_y) = (
            launcher.x() + launcher.width() / 2,
            launcher.y() + launcher.height() / 2,
        );
        let dot = pixel(frame, middle_x, middle_y).demultiply();
        let between = pixel(frame, middle_x + 2, middle_y + 2).demultiply();
        assert!(dot.red() > 230 && dot.green() > 230, "{dot:?}");
        assert!(near(between, palette.accent, 40), "{between:?}");
        assert_eq!(
            pixel(frame, client.x() + 10, client.y() + 10).demultiply(),
            red
        );
        assert_eq!(
            pixel(frame, client.right() - 20, client.bottom() - 2).demultiply(),
            red
        );
        // The bottom corners are round: the corner pixel isn't the app's.
        assert_ne!(
            pixel(frame, client.right() - 1, client.bottom() - 1).demultiply(),
            red
        );
        assert_ne!(
            pixel(frame, client.right() + 20, client.y() + 10).demultiply(),
            red
        );
        // The taskbar is frosted glass: the wallpaper, blurred and tinted.
        let bar = wm.taskbar_layout().expect("taskbar").bar;
        let (x, y) = (bar.x() + 900, bar.y() + 20);
        assert_ne!(pixel(frame, x, y), pixel(&wallpaper, x, y));
        assert!(near(
            pixel(frame, x, y).demultiply(),
            ColorU8::from_rgba(246, 247, 249, 255),
            24
        ));
        let rect = window_rect(&wm, id);
        assert_eq!(
            pixel(frame, rect.x() + 300, rect.y() + 3).demultiply(),
            palette.surface
        );
    }

    /// Whether `a` and `b` differ by at most `tolerance` in every channel.
    fn near(a: ColorU8, b: ColorU8, tolerance: u8) -> bool {
        a.red().abs_diff(b.red()) <= tolerance
            && a.green().abs_diff(b.green()) <= tolerance
            && a.blue().abs_diff(b.blue()) <= tolerance
    }

    fn window_rect(wm: &WindowManager, id: super::super::wm::WindowId) -> Rect {
        wm.window(id).expect("window").rect()
    }

    /// Whatever happens, redrawing only the damage leaves the same frame as
    /// redrawing everything.
    #[test]
    fn damage_redraws_match_a_full_redraw() {
        let mut wm = WindowManager::new(800, 600, Theme::default(), SeatMode::Agent);
        let first = wm.add_window("Files");
        let second = wm.add_window("Browser");
        let mut incremental = renderer(&wm);
        let damage = wm.take_damage();
        incremental.render(&wm, &damage);

        let blue = ColorU8::from_rgba(30, 60, 200, 255);
        wm.commit_client_buffer(first, solid_buffer(300, 200, blue), &[]);
        let translucent = ColorU8::from_rgba(0, 128, 0, 128);
        wm.commit_client_buffer(second, solid_buffer(500, 300, translucent), &[]);
        let now = Instant::now();
        let rect = window_rect(&wm, second);
        let steps = [
            InputEvent::PointerMove { x: 100, y: 100 },
            InputEvent::PointerDown {
                x: u16::try_from(rect.x() + 200).expect("x"),
                y: u16::try_from(rect.y() + 10).expect("y"),
                button: MouseButton::Left,
            },
            InputEvent::PointerMove { x: 400, y: 300 },
            InputEvent::PointerMove { x: 2, y: 300 },
            InputEvent::PointerUp {
                x: 2,
                y: 300,
                button: MouseButton::Left,
            },
            InputEvent::PointerMove { x: 790, y: 580 },
        ];
        for event in &steps {
            wm.handle_input(event, now);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
        }
        wm.set_mode(SeatMode::Human);
        wm.set_title(second, "Browser - Docs");
        let damage = wm.take_damage();
        incremental.render(&wm, &damage);

        let mut full = renderer(&wm);
        let (width, height) = wm.size();
        full.render(&wm, &[Rect::new_clamped(0, 0, width, height)]);
        // Curves clipped at a damage edge may anti-alias one level apart;
        // missing damage would differ by far more.
        let close = incremental
            .frame()
            .data()
            .iter()
            .zip(full.frame().data())
            .all(|(a, b)| a.abs_diff(*b) <= 1);
        assert!(close, "incremental redraw differs from a full redraw");
    }

    fn assert_matches_full_redraw(wm: &WindowManager, incremental: &ShellRenderer) {
        let mut full = renderer(wm);
        let (width, height) = wm.size();
        full.render(wm, &[Rect::new_clamped(0, 0, width, height)]);
        let close = incremental
            .frame()
            .data()
            .iter()
            .zip(full.frame().data())
            .all(|(a, b)| a.abs_diff(*b) <= 1);
        assert!(close, "incremental redraw differs from a full redraw");
    }

    fn app(name: &str, comment: Option<&str>) -> crate::apps::AppEntry {
        crate::apps::AppEntry {
            id: name.to_lowercase(),
            name: name.to_owned(),
            comment: comment.map(str::to_owned),
            program: name.to_lowercase().into(),
            args: Vec::new(),
            is_browser: false,
        }
    }

    fn press(wm: &mut WindowManager, event: &InputEvent) {
        wm.handle_input(event, Instant::now());
    }

    fn key(wm: &mut WindowManager, code: &str, keysym: u32) {
        let code = code.to_owned();
        press(
            wm,
            &InputEvent::KeyDown {
                keysym,
                code: code.clone(),
            },
        );
        press(wm, &InputEvent::KeyUp { keysym, code });
    }

    fn open_menu(wm: &mut WindowManager) {
        let launcher = wm.taskbar_layout().expect("taskbar").launcher;
        // On a screen too small for it, the press lands off the launcher.
        let (x, y) = (
            u16::try_from((launcher.x() + 4).max(0)).expect("x"),
            u16::try_from((launcher.y() + 4).max(0)).expect("y"),
        );
        press(
            wm,
            &InputEvent::PointerDown {
                x,
                y,
                button: MouseButton::Left,
            },
        );
        press(
            wm,
            &InputEvent::PointerUp {
                x,
                y,
                button: MouseButton::Left,
            },
        );
    }

    /// The Start menu draws over the windows in light and dark, its
    /// search, apps and empty state redrawn by damage alone.
    #[test]
    fn the_start_menu_draws_in_both_schemes() {
        for scheme in [ColorScheme::Light, ColorScheme::Dark] {
            let mut wm = WindowManager::new(800, 600, Theme::Mode(scheme), SeatMode::Agent);
            let id = wm.add_window("Behind");
            let red = ColorU8::from_rgba(220, 20, 20, 255);
            wm.commit_client_buffer(id, solid_buffer(2000, 2000, red), &[]);
            wm.set_apps(vec![
                app("Chromium", Some("Browse the web")),
                app("Files", None),
            ]);
            let mut incremental = renderer(&wm);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            let palette = wm.style().palette;
            let before = incremental.frame().clone();

            open_menu(&mut wm);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            assert_matches_full_redraw(&wm, &incremental);
            let layout = wm.launcher_menu_layout().expect("open");
            let frame = incremental.frame();
            let launcher = wm.taskbar_layout().expect("taskbar").launcher;
            let (x, y) = (launcher.x() + 2, launcher.y() + 18);
            assert_ne!(
                pixel(frame, x, y),
                pixel(&before, x, y),
                "the launcher looks pressed"
            );
            let card = layout.card;
            let (x, y) = (card.right() - 4, card.y() + card.height() / 2);
            assert_ne!(
                pixel(frame, x, y).demultiply(),
                red,
                "{scheme:?}: the card covers what is behind it"
            );
            let search = layout.search;
            assert_eq!(
                pixel(frame, search.right() - 4, search.y() + search.height() / 2).demultiply(),
                palette.card
            );
            // The first app is highlighted; its icon tile is the accent.
            let (_, first) = layout.rows().next().expect("a row");
            let (_, second) = layout.rows().nth(1).expect("a row");
            let tile = pixel(frame, first.x() + 22, first.y() + first.height() / 2 + 10);
            assert!(near(tile.demultiply(), palette.accent, 24), "{tile:?}");
            let highlight = |row: Rect| pixel(frame, row.right() - 4, row.y() + row.height() / 2);
            assert_ne!(highlight(first), highlight(second), "the highlight");

            // Hovering a row and moving the highlight redraw only rows,
            // and still match a full redraw.
            press(
                &mut wm,
                &InputEvent::PointerMove {
                    x: u16::try_from(second.x() + 20).expect("x"),
                    y: u16::try_from(second.y() + 4).expect("y"),
                },
            );
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            assert_matches_full_redraw(&wm, &incremental);
            key(&mut wm, "ArrowDown", 0);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            assert_matches_full_redraw(&wm, &incremental);

            // Searching for nothing that matches shows why.
            key(&mut wm, "KeyZ", u32::from('z'));
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            assert_matches_full_redraw(&wm, &incremental);
            assert_eq!(wm.launcher_menu_layout().expect("open").rows().count(), 0);

            key(&mut wm, "Escape", 0);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            assert_matches_full_redraw(&wm, &incremental);
            let (x, y) = (card.right() - 4, card.y() + card.height() / 2);
            assert_eq!(
                pixel(incremental.frame(), x, y),
                pixel(&before, x, y),
                "closed, what was behind it shows again"
            );
        }
    }

    #[test]
    fn the_start_menu_fits_narrow_and_short_screens() {
        for (width, height) in [(120, 400), (40, 120), (400, 60), (1, 1)] {
            let mut wm = WindowManager::new(width, height, Theme::default(), SeatMode::Agent);
            wm.set_apps(vec![app(
                "A very long application name indeed",
                Some("And a long description"),
            )]);
            let mut incremental = renderer(&wm);
            open_menu(&mut wm);
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            key(&mut wm, "KeyA", u32::from('a'));
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
            assert_matches_full_redraw(&wm, &incremental);
        }
    }

    /// The switcher's shadow is redrawn with it, a chosen text renderer
    /// stays through a theme font change, and previews stop at their
    /// buffer's edge.
    #[test]
    fn the_switcher_redraws_with_its_shadow_and_crisp_previews() {
        let mut wm = WindowManager::new(800, 600, Theme::default(), SeatMode::Agent);
        let first = wm.add_window("Files");
        wm.add_window("Mail");
        let green = ColorU8::from_rgba(10, 200, 10, 255);
        // Wide and short: scaled into a preview, it leaves room below.
        wm.commit_client_buffer(first, solid_buffer(400, 20, green), &[]);
        let mut incremental = renderer(&wm);
        let damage = wm.take_damage();
        incremental.render(&wm, &damage);
        wm.set_theme(Theme::Config(Box::new(hotseat_proto::ThemeConfig {
            font: Some("Inter".to_owned()),
            ..hotseat_proto::ThemeConfig::default()
        })));

        let now = Instant::now();
        for code in ["AltLeft", "Tab"] {
            wm.handle_input(
                &InputEvent::KeyDown {
                    keysym: 0,
                    code: code.to_owned(),
                },
                now,
            );
            let damage = wm.take_damage();
            incremental.render(&wm, &damage);
        }
        assert_eq!(wm.switcher().map(|switcher| switcher.selected), Some(1));
        assert_matches_full_redraw(&wm, &incremental);

        let (_, tiles) = wm.switcher_layout().expect("switcher");
        let (_, tile) = tiles
            .into_iter()
            .find(|&(id, _)| id == first)
            .expect("tile");
        let below = (tile.x() + 20, tile.bottom() - 12);
        assert_ne!(
            pixel(incremental.frame(), below.0, below.1).demultiply(),
            green
        );
        assert_eq!(
            pixel(incremental.frame(), tile.x() + 20, tile.y() + 34).demultiply(),
            green
        );
    }
}
