//! A region screenshot's overlay, over everything: a scrim dims the
//! screen but the selection, which a crisp white line and corner ticks
//! frame, with its size in a dark badge beside it. A screenshot is taken
//! once the overlay is gone, so none of it shows in one.

use tiny_skia::ColorU8;

use super::Canvas;
use crate::damage::Rect;
use crate::shell::to_f32;
use crate::shell::wm::{REGION_BADGE_HEIGHT, REGION_BADGE_MAX_WIDTH, REGION_EDGE, WindowManager};
use crate::ui::draw::{BADGE, LabelCache, WHITE, with_alpha};

/// The scrim over the screen but the selection.
const SCRIM: ColorU8 = ColorU8::from_rgba(0, 0, 0, 110);
/// The size badge's face, and its text's room either side.
const BADGE_FACE: ColorU8 = ColorU8::from_rgba(20, 20, 24, 225);
const BADGE_PADDING: i32 = 10;
/// The badge's hairline, so it stands off the scrim in the dark scheme.
const BADGE_EDGE: u8 = 48;
/// A corner tick's length along each edge.
const TICK: i32 = 14;

/// The overlay of the region screenshot under way.
pub(super) fn draw_region_screenshot(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    labels: &mut LabelCache,
) {
    if !wm.is_selecting_region() {
        return;
    }
    let Some(selection) = wm.region_selection() else {
        let area = canvas.area;
        canvas.fill_rect(area, SCRIM);
        return;
    };
    let (width, height) = wm.size();
    let (x, y, right, bottom) = (
        selection.x(),
        selection.y(),
        selection.right(),
        selection.bottom(),
    );
    for around in [
        Rect::new(0, 0, width, y),
        Rect::new(0, bottom, width, height - bottom),
        Rect::new(0, y, x, selection.height()),
        Rect::new(right, y, width - right, selection.height()),
    ]
    .into_iter()
    .flatten()
    {
        canvas.fill_rect(around, SCRIM);
    }
    canvas.outline(selection.outset(1), [0.0; 4], 1.0, WHITE);
    let edge = REGION_EDGE;
    let tick_x = TICK.min(i32::midpoint(selection.width(), 2 * edge));
    let tick_y = TICK.min(i32::midpoint(selection.height(), 2 * edge));
    for (corner_x, corner_y, along_x, along_y) in [
        (x - edge, y - edge, 1, 1),
        (right + edge, y - edge, -1, 1),
        (x - edge, bottom + edge, 1, -1),
        (right + edge, bottom + edge, -1, -1),
    ] {
        let across = |from: i32, length: i32, toward: i32| {
            if toward > 0 { from } else { from - length }
        };
        canvas.fill_rect(
            Rect::new_clamped(
                across(corner_x, tick_x, along_x),
                across(corner_y, edge, along_y),
                tick_x,
                edge,
            ),
            WHITE,
        );
        canvas.fill_rect(
            Rect::new_clamped(
                across(corner_x, edge, along_x),
                across(corner_y, tick_y, along_y),
                edge,
                tick_y,
            ),
            WHITE,
        );
    }
    draw_badge(canvas, wm, selection, labels);
}

/// The selection's size, such as `640 × 400`, in a pill beside it.
fn draw_badge(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    selection: Rect,
    labels: &mut LabelCache,
) {
    let size = format!("{} × {}", selection.width(), selection.height());
    let room = REGION_BADGE_MAX_WIDTH - 2 * BADGE_PADDING;
    let Some(label) = labels.get(&size, BADGE.tabular(), WHITE, room) else {
        return;
    };
    let Some(badge) = wm.region_badge(label.width() + 2 * BADGE_PADDING) else {
        return;
    };
    let radii = [to_f32(REGION_BADGE_HEIGHT) / 2.0; 4];
    canvas.fill_round(badge, radii, BADGE_FACE);
    canvas.outline(badge, radii, 1.0, with_alpha(WHITE, BADGE_EDGE));
    canvas.label_centered(
        label,
        badge.x() + BADGE_PADDING,
        badge.y() + badge.height() / 2,
    );
}

#[cfg(test)]
mod tests {
    use hotseat_proto::{InputEvent, MouseButton, SeatMode, Theme};
    use std::time::Instant;

    use super::*;
    use crate::shell::{ShellStyle, TextRenderer};

    #[test]
    fn small_selection_ticks_stay_inside_outset_bounds() {
        let mut wm = WindowManager::new(200, 160, Theme::default(), SeatMode::Human);
        let now = Instant::now();
        wm.handle_input(
            &InputEvent::KeyDown {
                keysym: 0,
                code: "ControlLeft".to_owned(),
            },
            now,
        );
        wm.handle_input(
            &InputEvent::KeyDown {
                keysym: 0,
                code: "ShiftLeft".to_owned(),
            },
            now,
        );
        wm.handle_input(
            &InputEvent::KeyDown {
                keysym: 0,
                code: "Digit4".to_owned(),
            },
            now,
        );
        wm.handle_input(
            &InputEvent::PointerDown {
                x: 80,
                y: 60,
                button: MouseButton::Left,
            },
            now,
        );
        wm.handle_input(&InputEvent::PointerMove { x: 82, y: 62 }, now);
        let selection = wm.region_selection().expect("2x2 selection");
        let outset = selection.outset(REGION_EDGE);
        let badge = wm.region_badge(REGION_BADGE_MAX_WIDTH).expect("badge");

        let style = ShellStyle::resolve(&Theme::default());
        let mut labels = LabelCache::new(TextRenderer::new(None));
        let mut canvas =
            Canvas::new(Rect::new_clamped(0, 0, 200, 160), 1, &[], style.palette).expect("canvas");
        draw_region_screenshot(&mut canvas, &wm, &mut labels);
        let pixmap = canvas.pixmap;

        // No pure-white tick pixel may land outside `selection.outset(REGION_EDGE)`
        // (ignoring the size badge pill, which has its own damage rect).
        for py in 45..80 {
            for px in 65..100 {
                let in_rect =
                    |r: Rect| px >= r.x() && px < r.right() && py >= r.y() && py < r.bottom();
                if !in_rect(outset) && !in_rect(badge) {
                    let pixel = pixmap
                        .pixel(
                            u32::try_from(px).expect("px"),
                            u32::try_from(py).expect("py"),
                        )
                        .expect("in bounds");
                    assert!(
                        pixel.red() < 200,
                        "stray tick pixel at ({px}, {py}) outside {outset:?}: {pixel:?}"
                    );
                }
            }
        }
    }
}
