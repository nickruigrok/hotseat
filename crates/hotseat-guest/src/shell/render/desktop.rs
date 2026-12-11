//! The desktop's icons, drawn on the wallpaper under the windows, and the
//! context menus, drawn over everything by the same widget as Files'.

use std::collections::HashMap;
use std::sync::Arc;

use tiny_skia::{Pixmap, PremultipliedColorU8, Transform};

use super::{CachedWallpaper, Canvas};
use crate::damage::Rect;
use crate::shell::wm::{
    ContextMenu, DESKTOP_ICON, DESKTOP_ICON_TOP, DESKTOP_LABEL, DESKTOP_LABEL_TOP, DESKTOP_LINE,
    DropMark, Hover, RENAME_PADDING, SHADOW_EXTENT, WindowManager,
};
use crate::shell::{TextStyle, to_f32, to_i32, to_u8};
use crate::ui::draw::{Label, LabelCache, WHITE, pixmap_height, rgb, with_alpha};
use crate::ui::text_field::TextField;
use crate::ui::tokens::{CARD_RADIUS, CONTROL_RADIUS, MENU_RISE};
use crate::ui::widgets::{MENU_SHADOW_EXTENT, Ui};

/// A label's room in its tile.
const LABEL_INSET: i32 = 5;
const BLACK: tiny_skia::ColorU8 = rgb(0, 0, 0);
/// How an icon a drag carries shows where it was.
pub(super) const DRAGGED_OPACITY: f32 = 0.4;
/// Padding around the icon for its hover/selection plate.
const ICON_PLATE_PAD: i32 = 5;
/// Padding around a selected label's accent pill.
const LABEL_PILL_PAD_X: i32 = 6;
const LABEL_PILL_RADIUS: f32 = 5.0;
/// Soft blurred drop shadow around unselected labels: padded room on every
/// side, wide blur radius, tight contact blur radius, and vertical drop.
const SHADOW_PAD: i32 = 4;
const SHADOW_WIDE_RADIUS: usize = 2;
const SHADOW_TIGHT_RADIUS: usize = 1;
const SHADOW_OFFSET_Y: i32 = 1;
/// The most labels [`DesktopLabels`] keeps; past this it starts over.
const MAX_DESKTOP_LABELS: usize = 256;

/// The desktop's labels, wrapped into lines, rasterized and their drop
/// shadows blurred once, so a redraw only copies pixels.
#[derive(Debug, Default)]
pub(super) struct DesktopLabels {
    labels: HashMap<String, Arc<WrappedLabel>>,
}

/// A label as drawn under its icon.
#[derive(Debug)]
struct WrappedLabel {
    /// The room it was wrapped to.
    room: i32,
    /// Its lines, with the drop shadow each casts at rest.
    lines: Vec<(Label, Option<Pixmap>)>,
}

impl DesktopLabels {
    /// `text` wrapped to `room`, from the cache or made now.
    fn get(&mut self, labels: &mut LabelCache, text: &str, room: i32) -> Arc<WrappedLabel> {
        if let Some(label) = self.labels.get(text).filter(|label| label.room == room) {
            return Arc::clone(label);
        }
        let (first, second) = wrap_lines(labels, text, DESKTOP_LABEL, room);
        let scale = labels.scale();
        let lines = [Some(first), second]
            .into_iter()
            .flatten()
            .filter_map(|line| labels.get(line, DESKTOP_LABEL, WHITE, room).cloned())
            .map(|line| {
                let shadow = soft_label_shadow(line.pixmap(), scale);
                (line, shadow)
            })
            .collect();
        let label = Arc::new(WrappedLabel { room, lines });
        if self.labels.len() >= MAX_DESKTOP_LABELS {
            self.labels.clear();
        }
        self.labels.insert(text.to_owned(), Arc::clone(&label));
        label
    }

    /// Forgets every label, as when the font changes.
    pub(super) fn clear(&mut self) {
        self.labels.clear();
    }
}

/// The icons on the canvas: a snug plate behind the hovered or selected
/// icon, the icon itself, and a crisp white label with a soft drop shadow
/// (or a tight accent pill when selected, or the rename field).
pub(super) fn draw_desktop(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    labels: &mut LabelCache,
    wrapped: &mut DesktopLabels,
) {
    let palette = canvas.palette;
    let focused = wm.desktop_focused();
    let rename = wm.desktop_rename();
    for (index, item) in wm.desktop_items().iter().enumerate() {
        let Some(tile) = wm.desktop_drawn_tile(index) else {
            continue;
        };
        if !canvas.visible(tile) {
            continue;
        }
        let icon = icon_rect(tile);
        let is_selected = wm.desktop_is_selected(index);
        let is_hovered = wm.hover() == Some(Hover::DesktopIcon(index));
        if is_selected || is_hovered {
            let plate = icon.outset(ICON_PLATE_PAD);
            let radii = [to_f32(CARD_RADIUS); 4];
            if is_selected {
                canvas.glass(plate, radii, palette.surface, CachedWallpaper::frosted);
                let (tint, edge) = if palette.dark {
                    (with_alpha(BLACK, 64), with_alpha(WHITE, 38))
                } else {
                    (with_alpha(BLACK, 24), with_alpha(BLACK, 26))
                };
                canvas.fill_round(plate, radii, tint);
                canvas.outline(plate, radii, 1.0, edge);
            } else {
                let tint = if palette.dark {
                    with_alpha(WHITE, 20)
                } else {
                    with_alpha(BLACK, 12)
                };
                canvas.fill_round(plate, radii, tint);
            }
        }
        if let Some(app_icon) = wm.desktop_icon(index) {
            // What a drag carries draws faded where it was, as what is
            // cut does until it is pasted.
            let opacity = if wm.desktop_dragged(index) || wm.desktop_cut(index) {
                DRAGGED_OPACITY
            } else {
                1.0
            };
            canvas.icon_faded(&app_icon, icon, palette.dark, labels, opacity);
        }
        match rename {
            Some((renamed, field, text)) if renamed == index => {
                draw_rename(canvas, field, text, labels);
            }
            _ => {
                let room = tile.width() - 2 * LABEL_INSET;
                let label = wrapped.get(labels, item.label(), room);
                draw_label(canvas, tile, &label, is_selected, focused);
            }
        }
    }
}

/// Where a drag over the desktop would drop: a free cell's outline, or a
/// ring around the folder or the Trash it would go into.
pub(super) fn draw_drop_mark(canvas: &mut Canvas<'_>, wm: &WindowManager) {
    let accent = canvas.palette.accent;
    let radii = [to_f32(CARD_RADIUS); 4];
    match wm.desktop_drop_mark() {
        Some(DropMark::Slot(tile)) => {
            let slot = tile.inset(2);
            canvas.fill_round(slot, radii, with_alpha(accent, 24));
            canvas.outline(slot, radii, 1.5, with_alpha(accent, 160));
        }
        Some(DropMark::Ring(tile)) => {
            canvas.outline(icon_rect(tile).outset(ICON_PLATE_PAD), radii, 2.0, accent);
        }
        None => {}
    }
}

/// The icon's square in a `tile`, centered near its top.
const fn icon_rect(tile: Rect) -> Rect {
    Rect::new_clamped(
        tile.x() + (tile.width() - DESKTOP_ICON) / 2,
        tile.y() + DESKTOP_ICON_TOP,
        DESKTOP_ICON,
        DESKTOP_ICON,
    )
}

/// An icon's label, centered under it in up to two lines, the second cut
/// with an ellipsis: pure white over a soft blurred drop shadow at rest,
/// or inside a tight accent pill when selected.
fn draw_label(
    canvas: &mut Canvas<'_>,
    tile: Rect,
    label: &WrappedLabel,
    selected: bool,
    focused: bool,
) {
    let palette = canvas.palette;
    if label.lines.is_empty() {
        return;
    }
    let center_x = tile.x() + tile.width() / 2;
    if selected {
        let widest = label
            .lines
            .iter()
            .map(|(line, _)| line.width())
            .max()
            .unwrap_or(0);
        let pill_w = (widest + 2 * LABEL_PILL_PAD_X).min(tile.width() - 2);
        let count = i32::try_from(label.lines.len()).unwrap_or(1);
        let pill = Rect::new_clamped(
            center_x - pill_w / 2,
            tile.y() + DESKTOP_LABEL_TOP - 1,
            pill_w,
            count * DESKTOP_LINE + 2,
        );
        let fill = if focused {
            palette.accent
        } else if palette.dark {
            with_alpha(rgb(0x47, 0x55, 0x69), 205)
        } else {
            with_alpha(rgb(0x64, 0x74, 0x8B), 180)
        };
        canvas.fill_round(pill, [LABEL_PILL_RADIUS; 4], fill);
    }
    for (index, (line, shadow)) in label.lines.iter().enumerate() {
        let center_y =
            tile.y() + DESKTOP_LABEL_TOP + 8 + i32::try_from(index).unwrap_or(0) * DESKTOP_LINE;
        let x = center_x - line.width() / 2;
        if !selected && let Some(shadow) = shadow {
            // Placed in the frame's pixels, as the label itself.
            let scale = canvas.scale;
            let y = center_y * scale - pixmap_height(line.pixmap()) / 2;
            let at = (
                (x - SHADOW_PAD) * scale,
                y + (SHADOW_OFFSET_Y - SHADOW_PAD) * scale,
            );
            canvas.image_at(shadow, at);
        }
        canvas.label_centered(line, x, center_y);
    }
}

/// A soft Gaussian-like drop shadow built from a rendered label's alpha
/// mask: a wide 3-pass blur for smooth legibility over bright wallpapers
/// combined with a subtle tight contact shadow, at the label's `scale`.
fn soft_label_shadow(label: &Pixmap, scale: i32) -> Option<Pixmap> {
    let scale = usize::try_from(scale.max(1)).ok()?;
    let pad = usize::try_from(SHADOW_PAD).ok()? * scale;
    let src_w = usize::try_from(label.width()).ok()?;
    let src_h = usize::try_from(label.height()).ok()?;
    let width = src_w.checked_add(2 * pad)?;
    let height = src_h.checked_add(2 * pad)?;
    let mut wide = vec![0.0_f32; width * height];
    let src = label.pixels();
    for row in 0..src_h {
        for col in 0..src_w {
            wide[(row + pad) * width + (col + pad)] =
                f32::from(src[row * src_w + col].alpha()) / 255.0;
        }
    }
    let mut tight = wide.clone();
    let mut scratch = vec![0.0_f32; width.max(height)];
    for _ in 0..3 {
        box_blur_2d(
            &mut wide,
            width,
            height,
            SHADOW_WIDE_RADIUS * scale,
            &mut scratch,
        );
    }
    box_blur_2d(
        &mut tight,
        width,
        height,
        SHADOW_TIGHT_RADIUS * scale,
        &mut scratch,
    );
    let mut shadow = Pixmap::new(u32::try_from(width).ok()?, u32::try_from(height).ok()?)?;
    for ((pixel, &w), &t) in shadow.pixels_mut().iter_mut().zip(&wide).zip(&tight) {
        let alpha = (w * 0.62 + t * 0.34).min(1.0);
        *pixel = PremultipliedColorU8::from_rgba(0, 0, 0, to_u8(alpha * 255.0))?;
    }
    Some(shadow)
}

/// Separable horizontal + vertical box blur over a `width` × `height`
/// scalar buffer, with zero outside the bounds.
fn box_blur_2d(values: &mut [f32], width: usize, height: usize, radius: usize, line: &mut [f32]) {
    let span = 2 * radius + 1;
    let divisor = f32::from(u16::try_from(span).unwrap_or(u16::MAX));
    for row in 0..height {
        let start = row * width;
        line[..width].copy_from_slice(&values[start..start + width]);
        for col in 0..width {
            let from = col.saturating_sub(radius);
            let to = (col + radius + 1).min(width);
            let sum: f32 = line[from..to].iter().sum();
            values[start + col] = sum / divisor;
        }
    }
    for col in 0..width {
        for row in 0..height {
            line[row] = values[row * width + col];
        }
        for row in 0..height {
            let from = row.saturating_sub(radius);
            let to = (row + radius + 1).min(height);
            let sum: f32 = line[from..to].iter().sum();
            values[row * width + col] = sum / divisor;
        }
    }
}

/// `text` in `style` in at most two lines of `room` pixels: the first
/// broken after the last space that fits, or else between characters; the
/// second is the rest, which drawing cuts with an ellipsis. Desktop icons
/// and the Start menu's tiles name their apps and files so.
pub(super) fn wrap_lines<'a>(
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

/// The box a name is edited in, drawn as Files' rename box: a card with
/// an accent ring, and the name scrolled to keep the caret in view, with
/// its selection and caret.
fn draw_rename(canvas: &mut Canvas<'_>, field: Rect, text: &TextField, labels: &mut LabelCache) {
    let (area, palette) = (canvas.area, canvas.palette);
    let mut hits: Vec<(Rect, ())> = Vec::new();
    let mut ui = Ui::new(
        &mut canvas.pixmap,
        labels,
        palette,
        (area.x(), area.y()),
        area,
        None,
        &mut hits,
    );
    let field = field.translate(-area.x(), -area.y());
    ui.field(field, CONTROL_RADIUS, true);
    let inner = Rect::new_clamped(
        field.x() + RENAME_PADDING,
        field.y(),
        field.width() - 2 * RENAME_PADDING,
        field.height(),
    );
    ui.field_line(inner, text, DESKTOP_LABEL, true, "");
}

/// The open context menu and its `Open with` or `Sort by` submenu, drawn over
/// everything by the same widget as Files' menus, with the items under the
/// pointer or the arrow keys lit: rising into place as it fades in, and
/// fading out where it was.
pub(super) fn draw_context_menu(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    labels: &mut LabelCache,
) {
    let Some((menu, shown)) = wm.drawn_context_menu() else {
        return;
    };
    if !canvas.visible(context_menu_area(wm).unwrap_or(menu.area())) {
        return;
    }
    if shown >= 1.0 {
        return draw_menu_cards(canvas, menu, labels);
    }
    let rise = if wm.context_menu().is_some() {
        to_i32(((1.0 - shown) * to_f32(MENU_RISE)).round())
    } else {
        0
    };
    if let Some(mut layer) = canvas.layer(canvas.area.translate(0, -rise)) {
        draw_menu_cards(&mut layer, menu, labels);
        canvas.composite(&layer, shown, Transform::from_translate(0.0, to_f32(rise)));
    }
}

/// A context menu's card and its open submenu's.
fn draw_menu_cards(canvas: &mut Canvas<'_>, menu: &ContextMenu, labels: &mut LabelCache) {
    let (area, palette) = (canvas.area, canvas.palette);
    let mut hits = Vec::new();
    let mut ui = Ui::new(
        &mut canvas.pixmap,
        labels,
        palette,
        (area.x(), area.y()),
        area,
        None,
        &mut hits,
    );
    let card = menu.rect.translate(-area.x(), -area.y());
    ui.menu_in(card, &menu.entries(), menu.hovered);
    if let (Some(card), Some(submenu)) = (menu.submenu(), &menu.submenu) {
        let card = card.translate(-area.x(), -area.y());
        ui.menu_in_scrolled(
            card,
            &submenu.entries(|index| index),
            submenu.hovered(),
            submenu.scroll_offset(),
        );
    }
}

/// Where the context menu draws, open or fading out, its submenu and
/// shadows included, and the room it rises from.
pub(super) fn context_menu_area(wm: &WindowManager) -> Option<Rect> {
    wm.drawn_context_menu().map(|(menu, _)| {
        let area = menu.area().outset(SHADOW_EXTENT.max(MENU_SHADOW_EXTENT));
        Rect::new_clamped(area.x(), area.y(), area.width(), area.height() + MENU_RISE)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::TextRenderer;

    #[test]
    fn wrap_lines_never_splits_a_multibyte_character() {
        let mut labels = LabelCache::new(TextRenderer::bitmap());
        for text in [
            "résumé—日本語🚀file.txt",
            "café über alles mit großen wörtern",
            "aaaaébbbb",
            "日本語ファイル名テスト.pdf",
        ] {
            for room in [8, 16, 24, 32, 48, 64, 80] {
                let (first, second) = wrap_lines(&mut labels, text, DESKTOP_LABEL, room);
                assert!(!first.is_empty(), "{text:?} at {room}");
                if let Some(rest) = second {
                    assert!(text.ends_with(rest), "{text:?} -> ({first:?}, {rest:?})");
                }
            }
        }
    }
}
