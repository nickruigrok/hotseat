//! The desktop's icons, drawn on the wallpaper under the windows, and the
//! context menus, drawn over everything as frosted popups.

use tiny_skia::PathBuilder;

use super::{CachedWallpaper, Canvas, Shadow, draw_popup};
use crate::damage::Rect;
use crate::shell::desktop::DesktopKind;
use crate::shell::text::TextStyle;
use crate::shell::to_f32;
use crate::shell::wm::{
    DESKTOP_ICON, DESKTOP_ICON_TOP, DESKTOP_LABEL_TOP, DESKTOP_LINE, Hover, SHADOW_EXTENT,
    WindowManager,
};
use crate::ui::draw::{self, BODY, CAPTION, LabelCache, WHITE, pixmap_width, rgb, with_alpha};
use crate::ui::icons::{AppIcon, Glyph};
use crate::ui::text_field::TextField;
use crate::ui::tokens::{CARD_RADIUS, CONTROL_RADIUS};

/// A label's room in its tile, and its style.
const LABEL_INSET: i32 = 4;
const LABEL: TextStyle = CAPTION;
const BLACK: tiny_skia::ColorU8 = rgb(0, 0, 0);
/// A file's page in its icon's square: its inset, corners and fold.
const PAGE_INSET: (i32, i32) = (6, 2);
const PAGE_RADIUS: f32 = 5.0;
const PAGE_FOLD: f32 = 9.0;
/// The glyph of each kind of file, in its own color.
const IMAGE_TINT: tiny_skia::ColorU8 = rgb(0x0D, 0x94, 0x88);
const PDF_TINT: tiny_skia::ColorU8 = rgb(0xE1, 0x1D, 0x48);
const TEXT_TINT: tiny_skia::ColorU8 = rgb(0x25, 0x63, 0xEB);
const CODE_TINT: tiny_skia::ColorU8 = rgb(0x7C, 0x3A, 0xED);
const ARCHIVE_TINT: tiny_skia::ColorU8 = rgb(0xD9, 0x77, 0x06);

/// The icons on the canvas: a frosted tile behind the hovered one and an
/// accent one behind the selected one, the icon, and the label in up to
/// two lines, or the box its name is edited in.
pub(super) fn draw_desktop(canvas: &mut Canvas<'_>, wm: &WindowManager, labels: &mut LabelCache) {
    let palette = canvas.palette;
    let selected = wm.desktop_selected();
    let rename = wm.desktop_rename();
    for (index, item) in wm.desktop_items().iter().enumerate() {
        let Some(tile) = wm.desktop_tile(index) else {
            continue;
        };
        if !canvas.visible(tile) {
            continue;
        }
        let radii = [to_f32(CARD_RADIUS); 4];
        let is_selected = selected == Some(index);
        if is_selected || wm.hover() == Some(Hover::DesktopIcon(index)) {
            canvas.glass(tile, radii, palette.surface, CachedWallpaper::frosted);
            let (tint, edge) = match (is_selected, palette.dark) {
                (true, true) => (
                    with_alpha(palette.accent, 84),
                    with_alpha(palette.accent, 210),
                ),
                (true, false) => (
                    with_alpha(palette.accent, 52),
                    with_alpha(palette.accent, 190),
                ),
                (false, true) => (with_alpha(WHITE, 18), with_alpha(WHITE, 40)),
                (false, false) => (with_alpha(WHITE, 56), with_alpha(WHITE, 150)),
            };
            canvas.fill_round(tile, radii, tint);
            canvas.outline(tile, radii, 1.0, edge);
        }
        let icon = Rect::new_clamped(
            tile.x() + (tile.width() - DESKTOP_ICON) / 2,
            tile.y() + DESKTOP_ICON_TOP,
            DESKTOP_ICON,
            DESKTOP_ICON,
        );
        match &item.kind {
            DesktopKind::Shortcut(app) => {
                canvas.icon(&AppIcon::for_app(app), icon, palette.dark, labels);
            }
            DesktopKind::Folder => canvas.icon(&AppIcon::Files, icon, palette.dark, labels),
            DesktopKind::File(glyph) => draw_file(canvas, icon, *glyph),
        }
        match rename {
            Some((renamed, field, text)) if renamed == index => {
                draw_rename(canvas, field, text, labels);
            }
            _ => draw_label(canvas, tile, item.label(), labels),
        }
    }
}

/// A file's icon: a page with its corner folded, and its kind's glyph.
fn draw_file(canvas: &mut Canvas<'_>, square: Rect, glyph: Glyph) {
    let palette = canvas.palette;
    let page = Rect::new_clamped(
        square.x() + PAGE_INSET.0,
        square.y() + PAGE_INSET.1,
        square.width() - 2 * PAGE_INSET.0,
        square.height() - 2 * PAGE_INSET.1,
    );
    let (paper, fold, edge) = if palette.dark {
        (
            rgb(0x2B, 0x31, 0x3C),
            rgb(0x3D, 0x45, 0x52),
            with_alpha(WHITE, 46),
        )
    } else {
        (
            rgb(0xFF, 0xFF, 0xFF),
            rgb(0xE2, 0xE8, 0xF0),
            with_alpha(BLACK, 38),
        )
    };
    // A soft shadow under the page lifts it off the wallpaper.
    canvas.fill_round(
        page.translate(0, 1),
        [PAGE_RADIUS; 4],
        with_alpha(BLACK, 40),
    );
    canvas.fill_round(page, [PAGE_RADIUS; 4], paper);
    canvas.outline(page, [PAGE_RADIUS; 4], 1.0, edge);
    let (right, top) = (to_f32(page.right()), to_f32(page.y()));
    let mut corner = PathBuilder::new();
    corner.move_to(right - PAGE_FOLD, top);
    corner.line_to(right - PAGE_FOLD, top + PAGE_FOLD - 2.0);
    corner.quad_to(
        right - PAGE_FOLD,
        top + PAGE_FOLD,
        right - PAGE_FOLD + 2.0,
        top + PAGE_FOLD,
    );
    corner.line_to(right, top + PAGE_FOLD);
    corner.close();
    if let Some(corner) = corner.finish() {
        draw::fill_path(&mut canvas.pixmap, &corner, fold, canvas.transform);
    }
    let tint = match glyph {
        Glyph::Image => IMAGE_TINT,
        Glyph::Pdf => PDF_TINT,
        Glyph::Text => TEXT_TINT,
        Glyph::Code => CODE_TINT,
        Glyph::Archive => ARCHIVE_TINT,
        _ => palette.text_muted,
    };
    let center = (
        page.x() + page.width() / 2,
        page.y() + page.height() / 2 + 3,
    );
    canvas.glyph(glyph, center, tint);
}

/// An icon's label, centered under it in up to two lines, the second cut
/// with an ellipsis; set off from any wallpaper by a halo, light under
/// dark text and dark under light text.
fn draw_label(canvas: &mut Canvas<'_>, tile: Rect, text: &str, labels: &mut LabelCache) {
    let palette = canvas.palette;
    let room = tile.width() - 2 * LABEL_INSET;
    let (first, second) = wrap(labels, text, room);
    let halo = if palette.dark {
        with_alpha(BLACK, 120)
    } else {
        with_alpha(WHITE, 170)
    };
    let center_x = tile.x() + tile.width() / 2;
    for (line, text) in [Some(first), second].into_iter().flatten().enumerate() {
        let center_y =
            tile.y() + DESKTOP_LABEL_TOP + 8 + i32::try_from(line).unwrap_or(0) * DESKTOP_LINE;
        let Some(shade) = labels.get(text, LABEL, halo, room).cloned() else {
            continue;
        };
        let x = center_x - pixmap_width(&shade) / 2;
        for (dx, dy) in [
            (-1, 0),
            (1, 0),
            (0, -1),
            (0, 1),
            (-1, -1),
            (1, -1),
            (-1, 1),
            (1, 1),
        ] {
            canvas.label_centered(&shade, x + dx, center_y + dy);
        }
        if palette.dark {
            // And a shadow just below, as light text on a pale wallpaper
            // needs.
            canvas.label_centered(&shade, x, center_y + 1);
        }
        if let Some(label) = labels.get(text, LABEL, palette.text, room) {
            canvas.label_centered(label, x, center_y);
        }
    }
}

/// `text` in at most two lines of `room` pixels: the first broken after
/// the last space that fits, or else between characters; the second is
/// the rest, which drawing cuts with an ellipsis.
fn wrap<'a>(labels: &mut LabelCache, text: &'a str, room: i32) -> (&'a str, Option<&'a str>) {
    let width = |labels: &mut LabelCache, bytes: usize| labels.cursor_x(text, bytes, LABEL);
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

/// The box a name is edited in: the name, its selection and the caret.
fn draw_rename(canvas: &mut Canvas<'_>, field: Rect, text: &TextField, labels: &mut LabelCache) {
    let palette = canvas.palette;
    let radii = [to_f32(CONTROL_RADIUS); 4];
    canvas.fill_round(field, radii, palette.card);
    canvas.outline(field, radii, 1.0, palette.accent);
    let (text_x, room) = (field.x() + LABEL_INSET, field.width() - 2 * LABEL_INSET);
    let center_y = field.y() + field.height() / 2;
    let name = text.text();
    let at = |labels: &mut LabelCache, bytes: usize| labels.cursor_x(name, bytes, LABEL).min(room);
    let selection = text.selection();
    if selection.is_empty() {
        let caret = text_x + at(labels, text.caret());
        canvas.fill_rect(
            Rect::new_clamped(caret, center_y - 7, 1, 14),
            palette.accent,
        );
    } else {
        let (start, end) = (at(labels, selection.start), at(labels, selection.end));
        canvas.fill_rect(
            Rect::new_clamped(text_x + start, center_y - 8, end - start, 16),
            with_alpha(palette.accent, 72),
        );
    }
    if let Some(label) = labels.get(name, LABEL, palette.text, room) {
        canvas.label_centered(label, text_x, center_y);
    }
}

/// The open context menu, a frosted card over everything, with the item
/// under the pointer lit.
pub(super) fn draw_context_menu(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    shadow: Option<&Shadow>,
    labels: &mut LabelCache,
) {
    let Some(menu) = wm.context_menu() else {
        return;
    };
    if !canvas.visible(menu.rect.outset(SHADOW_EXTENT)) {
        return;
    }
    let palette = canvas.palette;
    let behind = canvas.vibrancy(menu.rect);
    draw_popup(canvas, &palette, menu.rect, shadow, behind.as_ref());
    for (index, command) in menu.commands.iter().enumerate() {
        let Some(row) = menu.item(index) else {
            continue;
        };
        if menu.hovered == Some(index) {
            canvas.fill_round(row, [to_f32(CONTROL_RADIUS); 4], palette.hover);
        }
        let room = row.width() - 24;
        if let Some(label) = labels.get(command.label(), BODY, palette.text, room) {
            canvas.label_centered(label, row.x() + 12, row.y() + row.height() / 2);
        }
    }
}

/// Where the open context menu draws, its shadow included.
pub(super) fn context_menu_area(wm: &WindowManager) -> Option<Rect> {
    wm.context_menu()
        .map(|menu| menu.rect.outset(SHADOW_EXTENT))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::TextRenderer;

    #[test]
    fn wrap_never_splits_a_multibyte_character() {
        let mut labels = LabelCache::new(TextRenderer::bitmap());
        for text in [
            "résumé—日本語🚀file.txt",
            "café über alles mit großen wörtern",
            "aaaaébbbb",
            "日本語ファイル名テスト.pdf",
        ] {
            for room in [8, 16, 24, 32, 48, 64, 80] {
                let (first, second) = wrap(&mut labels, text, room);
                assert!(!first.is_empty(), "{text:?} at {room}");
                if let Some(rest) = second {
                    assert!(text.ends_with(rest), "{text:?} -> ({first:?}, {rest:?})");
                }
            }
        }
    }
}
