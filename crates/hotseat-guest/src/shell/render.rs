//! The software compositor: draws the desktop, windows and chrome with
//! `tiny-skia` into one persistent RGBA frame, redrawing only damage.

use std::collections::HashMap;

use tiny_skia::{
    ColorU8, FillRule, FilterQuality, Paint, Path, PathBuilder, Pattern, Pixmap, PixmapPaint,
    SpreadMode, Stroke, Transform,
};

use super::text::TextRenderer;
use super::wm::{Placement, SHADOW_EXTENT, TITLEBAR_HEIGHT, TitleButton, Window, WindowManager};
use super::{to_f32, to_i32};
use crate::damage::Rect;

/// Label sizes in pixels.
const TITLE_SIZE: f32 = 13.0;
const LABEL_SIZE: f32 = 12.0;
/// Labels cached before the cache starts over.
const MAX_CACHED_LABELS: usize = 256;
/// Cubic control-point distance that approximates a quarter circle.
const ARC: f32 = 0.552_284_8;
/// Drop shadow layers, each spreading this much further.
const SHADOW_LAYERS: u8 = 4;
const SHADOW_SPREAD: i32 = 3;
const SHADOW_OFFSET: i32 = 2;

/// Draws the shell into a persistent premultiplied RGBA frame.
#[derive(Debug)]
pub struct ShellRenderer {
    frame: Pixmap,
    labels: Labels,
}

#[derive(Debug)]
struct Labels {
    text: TextRenderer,
    /// The theme font `text` was loaded for.
    font: Option<String>,
    /// Whether `text` follows the theme's font; not when the caller chose
    /// it.
    themed: bool,
    cache: HashMap<LabelKey, Pixmap>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LabelKey {
    text: String,
    size: u32,
    color: [u8; 4],
    max_width: i32,
}

impl Labels {
    fn get(&mut self, text: &str, size: f32, color: ColorU8, max_width: i32) -> Option<&Pixmap> {
        let key = LabelKey {
            text: text.to_owned(),
            size: size.to_bits(),
            color: [color.red(), color.green(), color.blue(), color.alpha()],
            max_width,
        };
        if !self.cache.contains_key(&key) {
            if self.cache.len() >= MAX_CACHED_LABELS {
                self.cache.clear();
            }
            let label = self.text.rasterize(text, size, color, max_width)?;
            self.cache.insert(key.clone(), label);
        }
        self.cache.get(&key)
    }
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
            labels: Labels {
                text,
                font: wm.style().font.clone(),
                themed,
                cache: HashMap::new(),
            },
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
        if self.labels.themed && self.labels.font != wm.style().font {
            self.labels.font.clone_from(&wm.style().font);
            self.labels.text = TextRenderer::new(self.labels.font.as_deref());
            self.labels.cache.clear();
        }
        let full = [screen];
        let rects = if resized { &full[..] } else { damage };
        for rect in rects.iter().filter_map(|rect| rect.intersect(screen)) {
            self.redraw(wm, rect);
        }
    }

    fn redraw(&mut self, wm: &WindowManager, rect: Rect) {
        let Some(mut canvas) = Canvas::new(rect) else {
            return;
        };
        draw_scene(&mut canvas, wm, &mut self.labels);
        canvas.copy_into(&mut self.frame);
    }
}

/// A damaged rectangle being drawn: a pixmap of its size, with drawing in
/// screen coordinates shifted onto it.
struct Canvas {
    pixmap: Pixmap,
    area: Rect,
    transform: Transform,
}

impl Canvas {
    fn new(area: Rect) -> Option<Self> {
        Some(Self {
            pixmap: Pixmap::new(
                u32::try_from(area.width()).ok()?,
                u32::try_from(area.height()).ok()?,
            )?,
            area,
            transform: Transform::from_translate(-to_f32(area.x()), -to_f32(area.y())),
        })
    }

    fn visible(&self, rect: Rect) -> bool {
        rect.intersect(self.area).is_some()
    }

    fn fill(&mut self, path: &Path, color: ColorU8) {
        let paint = solid(color);
        self.pixmap
            .fill_path(path, &paint, FillRule::Winding, self.transform, None);
    }

    fn fill_rect(&mut self, rect: Rect, color: ColorU8) {
        self.fill_round(rect, [0.0; 4], color);
    }

    fn fill_round(&mut self, rect: Rect, radii: [f32; 4], color: ColorU8) {
        if self.visible(rect)
            && let Some(path) = rounded(rect, radii, 0.0)
        {
            self.fill(&path, color);
        }
    }

    /// A one pixel hairline just inside `rect`.
    fn outline(&mut self, rect: Rect, radii: [f32; 4], width: f32, color: ColorU8) {
        if self.visible(rect.outset(1))
            && let Some(path) = rounded(rect, radii, width / 2.0)
        {
            self.stroke(&path, width, color);
        }
    }

    fn stroke(&mut self, path: &Path, width: f32, color: ColorU8) {
        let paint = solid(color);
        let stroke = Stroke {
            width,
            ..Stroke::default()
        };
        self.pixmap
            .stroke_path(path, &paint, &stroke, self.transform, None);
    }

    fn line(&mut self, from: (f32, f32), to: (f32, f32), color: ColorU8) {
        let mut path = PathBuilder::new();
        path.move_to(from.0, from.1);
        path.line_to(to.0, to.1);
        if let Some(path) = path.finish() {
            self.stroke(&path, 1.0, color);
        }
    }

    /// Draws `image` with its top-left corner at `x`, `y` on the screen.
    fn image(&mut self, image: &Pixmap, x: i32, y: i32) {
        self.pixmap.draw_pixmap(
            x - self.area.x(),
            y - self.area.y(),
            image.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            None,
        );
    }

    /// Draws `image` scaled by `scale` from `origin`, clipped to `clip`
    /// and to the whole pixels the scaled image covers, so its edges never
    /// smear past it.
    fn image_in(&mut self, image: &Pixmap, origin: (i32, i32), scale: f32, clip: Rect) {
        let scaled = |pixels: u32| to_i32(image_side(pixels) * scale);
        let Some(clip) = Rect::new(
            origin.0,
            origin.1,
            scaled(image.width()),
            scaled(image.height()),
        )
        .and_then(|drawn| drawn.intersect(clip))
        .filter(|&clip| self.visible(clip)) else {
            return;
        };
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
            ..Paint::default()
        };
        if let Some(path) = rounded(clip, [0.0; 4], 0.0) {
            self.pixmap
                .fill_path(&path, &paint, FillRule::Winding, self.transform, None);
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

fn solid(color: ColorU8) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color_rgba8(color.red(), color.green(), color.blue(), color.alpha());
    paint
}

fn with_alpha(color: ColorU8, alpha: u8) -> ColorU8 {
    ColorU8::from_rgba(color.red(), color.green(), color.blue(), alpha)
}

/// `rect` with corner radii `[top-left, top-right, bottom-right,
/// bottom-left]`, shrunk by `inset` on every side.
fn rounded(rect: Rect, radii: [f32; 4], inset: f32) -> Option<Path> {
    let (left, top) = (to_f32(rect.x()) + inset, to_f32(rect.y()) + inset);
    let (right, bottom) = (to_f32(rect.right()) - inset, to_f32(rect.bottom()) - inset);
    let limit = ((right - left).min(bottom - top) / 2.0).max(0.0);
    let [tl, tr, br, bl] = radii.map(|radius| (radius - inset).clamp(0.0, limit));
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

fn draw_scene(canvas: &mut Canvas, wm: &WindowManager, labels: &mut Labels) {
    let palette = wm.style().palette;
    canvas.fill_rect(canvas.area, palette.wallpaper);

    if wm.is_borderless() {
        if let Some(window) = wm.visible_windows().last() {
            draw_client(canvas, wm, window);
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
            canvas.fill_round(inner, [8.0; 4], with_alpha(palette.accent, 56));
            canvas.outline(inner, [8.0; 4], 1.0, with_alpha(palette.accent, 160));
        }
        draw_window(canvas, wm, window, Some(window.id()) == focused, labels);
    }
    draw_taskbar(canvas, wm, labels);
    draw_overlays(canvas, wm);
    draw_switcher(canvas, wm, labels);
}

/// Apps' menus and tooltips, unframed where they placed them.
fn draw_overlays(canvas: &mut Canvas, wm: &WindowManager) {
    for overlay in wm.overlays() {
        let rect = overlay.rect();
        if let Some(buffer) = overlay.buffer() {
            canvas.image_in(buffer, (rect.x(), rect.y()), 1.0, rect);
        }
    }
}

fn draw_window(
    canvas: &mut Canvas,
    wm: &WindowManager,
    window: &Window,
    focused: bool,
    labels: &mut Labels,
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
    let top = [radius, radius, 0.0, 0.0];

    if floating {
        let strength = if focused { 1 } else { 2 };
        for layer in 1..=SHADOW_LAYERS {
            let spread = SHADOW_SPREAD * i32::from(layer);
            let alpha = palette.shadow.alpha() / (layer + 1) / strength;
            let shadow = rect.outset(spread).translate(0, SHADOW_OFFSET);
            let corner = radius + to_f32(spread);
            canvas.fill_round(shadow, [corner; 4], with_alpha(palette.shadow, alpha));
        }
    }

    canvas.fill_round(rect, top, palette.window);
    draw_client(canvas, wm, window);
    let bar = Rect::new_clamped(rect.x(), rect.y(), rect.width(), TITLEBAR_HEIGHT);
    canvas.fill_round(bar, top, palette.surface);
    canvas.fill_rect(
        Rect::new_clamped(rect.x(), bar.bottom() - 1, rect.width(), 1),
        palette.border,
    );
    canvas.outline(rect, top, 1.0, palette.border);

    let text_color = if focused {
        palette.text
    } else {
        palette.text_muted
    };
    let area = wm.title_area(rect);
    if canvas.visible(area)
        && let Some(title) = labels.get(window.title(), TITLE_SIZE, text_color, area.width())
    {
        let y = area.y() + (TITLEBAR_HEIGHT - pixmap_height(title)) / 2;
        canvas.image(title, area.x(), y);
    }

    for (button, area) in wm.title_buttons(rect).into_iter().flatten() {
        if !canvas.visible(area) {
            continue;
        }
        let hovered = wm.hover() == Some(super::wm::Hover::Button(window.id(), button));
        let pressed = wm.pressed() == Some((window.id(), button));
        let corner = [
            if area.x() == rect.x() { radius } else { 0.0 },
            if area.right() == rect.right() {
                radius
            } else {
                0.0
            },
            0.0,
            0.0,
        ];
        let close = button == TitleButton::Close;
        let background = match (close, hovered || pressed) {
            (true, true) => Some(palette.close),
            (false, true) if pressed => Some(palette.pressed),
            (false, true) => Some(palette.hover),
            (_, false) => None,
        };
        if let Some(background) = background {
            canvas.fill_round(area, corner, background);
        }
        let glyph = if close && (hovered || pressed) {
            ColorU8::from_rgba(255, 255, 255, 255)
        } else {
            text_color
        };
        draw_glyph(canvas, button, area, floating, glyph);
    }
}

/// Crisp 10 px minimize, maximize or restore, and close glyphs.
fn draw_glyph(
    canvas: &mut Canvas,
    button: TitleButton,
    area: Rect,
    floating: bool,
    color: ColorU8,
) {
    let x = to_f32(area.x() + area.width() / 2 - 5);
    let y = to_f32(area.y() + area.height() / 2 - 5);
    match button {
        TitleButton::Minimize => canvas.line((x, y + 5.5), (x + 10.0, y + 5.5), color),
        TitleButton::Maximize if floating => {
            canvas.outline(
                Rect::new_clamped(
                    area.x() + area.width() / 2 - 5,
                    area.y() + area.height() / 2 - 5,
                    10,
                    10,
                ),
                [1.0; 4],
                1.0,
                color,
            );
        }
        TitleButton::Maximize => {
            let front = Rect::new_clamped(
                area.x() + area.width() / 2 - 5,
                area.y() + area.height() / 2 - 3,
                8,
                8,
            );
            canvas.outline(front, [1.0; 4], 1.0, color);
            canvas.line((x + 2.5, y + 2.0), (x + 2.5, y + 0.5), color);
            canvas.line((x + 2.5, y + 0.5), (x + 9.5, y + 0.5), color);
            canvas.line((x + 9.5, y + 0.5), (x + 9.5, y + 7.5), color);
            canvas.line((x + 9.5, y + 7.5), (x + 8.0, y + 7.5), color);
        }
        TitleButton::Close => {
            canvas.line((x, y), (x + 10.0, y + 10.0), color);
            canvas.line((x + 10.0, y), (x, y + 10.0), color);
        }
    }
}

/// The app's pixels, clipped to its client area.
fn draw_client(canvas: &mut Canvas, wm: &WindowManager, window: &Window) {
    let client = wm.client_rect(window);
    if wm.is_borderless() {
        canvas.fill_rect(client, wm.style().palette.window);
    }
    if let Some(buffer) = window.buffer() {
        canvas.image_in(buffer, (client.x(), client.y()), 1.0, client);
    }
}

fn draw_taskbar(canvas: &mut Canvas, wm: &WindowManager, labels: &mut Labels) {
    let Some(layout) = wm.taskbar_layout() else {
        return;
    };
    if !canvas.visible(layout.bar) {
        return;
    }
    let palette = wm.style().palette;
    let bar = layout.bar;
    canvas.fill_rect(bar, palette.surface);
    let edge_y = if bar.y() == 0 {
        bar.bottom() - 1
    } else {
        bar.y()
    };
    canvas.fill_rect(
        Rect::new_clamped(bar.x(), edge_y, bar.width(), 1),
        palette.border,
    );

    let launcher = layout.launcher;
    if wm.hover() == Some(super::wm::Hover::Launcher) {
        canvas.fill_round(launcher, [6.0; 4], palette.hover);
    }
    // Four tiles, like a start button.
    let tile = 7;
    let gap = 2;
    let origin_x = launcher.x() + (launcher.width() - 2 * tile - gap) / 2;
    let origin_y = launcher.y() + (launcher.height() - 2 * tile - gap) / 2;
    for (column, row) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
        let square = Rect::new_clamped(
            origin_x + column * (tile + gap),
            origin_y + row * (tile + gap),
            tile,
            tile,
        );
        canvas.fill_round(square, [1.5; 4], palette.accent);
    }

    let focused = wm.focused();
    for (id, pill) in &layout.pills {
        let Some(window) = wm.window(*id) else {
            continue;
        };
        let active = focused == Some(*id);
        if active || wm.hover() == Some(super::wm::Hover::Pill(*id)) {
            canvas.fill_round(*pill, [6.0; 4], palette.hover);
        }
        let color = if window.is_minimized() {
            palette.text_muted
        } else {
            palette.text
        };
        let padding = 10;
        if let Some(label) = labels.get(
            window.title(),
            LABEL_SIZE,
            color,
            pill.width() - 2 * padding,
        ) {
            let y = pill.y() + (pill.height() - pixmap_height(label)) / 2;
            canvas.image(label, pill.x() + padding, y);
        }
        if !window.is_minimized() {
            let (width, color) = if active {
                (16, palette.accent)
            } else {
                (6, palette.text_muted)
            };
            let indicator = Rect::new_clamped(
                pill.x() + (pill.width() - width) / 2,
                pill.bottom() - 3,
                width,
                3,
            );
            canvas.fill_round(indicator, [1.5; 4], color);
        }
    }

    if let Some(dot) = layout.mode_dot
        && let Some(circle) = PathBuilder::from_circle(
            to_f32(dot.x()) + to_f32(dot.width()) / 2.0,
            to_f32(dot.y()) + to_f32(dot.height()) / 2.0,
            to_f32(dot.width()) / 2.0,
        )
    {
        canvas.fill(&circle, palette.mode_color(wm.mode()));
    }
    if let Some(clock) = layout.clock
        && let Some(label) = labels.get(wm.clock(), LABEL_SIZE, palette.text, clock.width())
    {
        let x = clock.x() + (clock.width() - pixmap_width(label)) / 2;
        let y = clock.y() + (clock.height() - pixmap_height(label)) / 2;
        canvas.image(label, x, y);
    }
}

fn draw_switcher(canvas: &mut Canvas, wm: &WindowManager, labels: &mut Labels) {
    let (Some(switcher), Some((card, tiles))) = (wm.switcher(), wm.switcher_layout()) else {
        return;
    };
    if !canvas.visible(card.outset(SHADOW_EXTENT)) {
        return;
    }
    let palette = wm.style().palette;
    for layer in 1..=SHADOW_LAYERS {
        let spread = SHADOW_SPREAD * i32::from(layer);
        let alpha = palette.shadow.alpha() / (layer + 1);
        canvas.fill_round(
            card.outset(spread).translate(0, SHADOW_OFFSET),
            [12.0 + to_f32(spread); 4],
            with_alpha(palette.shadow, alpha),
        );
    }
    canvas.fill_round(card, [12.0; 4], palette.surface);
    canvas.outline(card, [12.0; 4], 1.0, palette.border);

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
            LABEL_SIZE,
            palette.text,
            tile.width() - 2 * padding,
        ) {
            canvas.image(label, tile.x() + padding, tile.y() + padding);
        }
        let preview = Rect::new_clamped(
            tile.x() + padding,
            tile.y() + 32,
            tile.width() - 2 * padding,
            tile.height() - 32 - padding,
        );
        canvas.fill_round(preview, [4.0; 4], palette.window);
        if let Some(buffer) = window.buffer() {
            let scale = (to_f32(preview.width()) / image_side(buffer.width()))
                .min(to_f32(preview.height()) / image_side(buffer.height()));
            canvas.image_in(buffer, (preview.x(), preview.y()), scale, preview);
        }
    }
}

fn image_side(pixels: u32) -> f32 {
    to_f32(i32::try_from(pixels).unwrap_or(i32::MAX).max(1))
}

fn pixmap_width(pixmap: &Pixmap) -> i32 {
    i32::try_from(pixmap.width()).unwrap_or(0)
}

fn pixmap_height(pixmap: &Pixmap) -> i32 {
    i32::try_from(pixmap.height()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use hotseat_proto::{InputEvent, MouseButton, SeatMode, Theme};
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
        assert_eq!(pixel(frame, 1000, 5).demultiply(), palette.wallpaper);
        assert_eq!(
            pixel(frame, client.x() + 10, client.y() + 10).demultiply(),
            red
        );
        assert_eq!(
            pixel(frame, client.right() - 2, client.bottom() - 2).demultiply(),
            red
        );
        assert_ne!(
            pixel(frame, client.right() + 20, client.y() + 10).demultiply(),
            red
        );
        let bar = wm.taskbar_layout().expect("taskbar").bar;
        assert_eq!(
            pixel(frame, bar.x() + 600, bar.y() + 5).demultiply(),
            palette.surface
        );
        let rect = window_rect(&wm, id);
        assert_eq!(
            pixel(frame, rect.x() + 300, rect.y() + 3).demultiply(),
            palette.surface
        );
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
