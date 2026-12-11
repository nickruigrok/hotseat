//! The Control Center's volume row: the mute button at its left, the
//! slider, its track filled in the accent up to a raised thumb, and the
//! volume in percent at its right, in figures of one width so nothing
//! moves as it changes.

use super::Canvas;
use crate::damage::Rect;
use crate::shell::to_f32;
use crate::shell::wm::{PERCENT_ROOM, VOLUME_THUMB, VOLUME_TRACK, VolumeRow, WindowManager};
use crate::ui::draw::{BODY, LabelCache, WHITE, rgb, with_alpha};
use crate::ui::tokens::CONTROL_RADIUS;

/// How dark the thumb's shadow is, and how far below it it falls.
const THUMB_SHADOW: u8 = 48;
const THUMB_DROP: f32 = 1.0;
/// How much larger the thumb grows while hovered or held.
const THUMB_LIFT: f32 = 1.0;
/// How faint the track is past the thumb.
const TRACK_ALPHA: u8 = 60;

/// The volume row at `row`; its mute button lit when `(hovered, pressed)`
/// and its thumb lifted when `lifted`.
pub(super) fn draw_volume_row(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    row: &VolumeRow,
    (mute, lifted): ((bool, bool), bool),
    labels: &mut LabelCache,
) {
    let palette = canvas.palette;
    let radii = [to_f32(CONTROL_RADIUS); 4];
    match mute {
        (_, true) => canvas.fill_round(row.mute, radii, palette.pressed),
        (true, false) => canvas.fill_round(row.mute, radii, palette.hover),
        (false, false) => {}
    }
    let silent = wm.is_silent();
    let ink = if silent {
        palette.text_muted
    } else {
        palette.text
    };
    let button = row.mute;
    canvas.glyph(
        wm.audio_glyph(),
        (
            button.x() + button.width() / 2,
            button.y() + button.height() / 2,
        ),
        ink,
    );

    draw_slider(canvas, wm, row, lifted);

    let percent = format!("{}%", if wm.is_muted() { 0 } else { wm.volume() });
    if let Some(label) = labels.get(&percent, BODY.tabular(), ink, PERCENT_ROOM) {
        let rect = row.percent;
        canvas.label_centered(
            label,
            rect.right() - label.width(),
            rect.y() + rect.height() / 2,
        );
    }
}

/// The slider: the track, faint past the thumb and in the accent up to
/// it, and the thumb, white in a hairline ring over a soft shadow, grown
/// a little while `lifted`.
fn draw_slider(canvas: &mut Canvas<'_>, wm: &WindowManager, row: &VolumeRow, lifted: bool) {
    let palette = canvas.palette;
    let track = row.track;
    let middle = track.y() + track.height() / 2;
    let heard = if wm.is_muted() { 0 } else { wm.volume() };
    let thumb = row.thumb_x(heard);
    let radii = [to_f32(VOLUME_TRACK) / 2.0; 4];
    let bar = |from: i32, to: i32| {
        Rect::new_clamped(
            from - VOLUME_TRACK / 2,
            middle - VOLUME_TRACK / 2,
            to - from + VOLUME_TRACK,
            VOLUME_TRACK,
        )
    };
    canvas.fill_round(
        bar(track.x(), track.right()),
        radii,
        with_alpha(palette.text_muted, TRACK_ALPHA),
    );
    if heard > 0 {
        canvas.fill_round(bar(track.x(), thumb), radii, palette.accent);
    }

    let radius = to_f32(VOLUME_THUMB) / 2.0 + if lifted { THUMB_LIFT } else { 0.0 };
    let center = (to_f32(thumb), to_f32(middle));
    canvas.circle(
        (center.0, center.1 + THUMB_DROP),
        radius + 0.5,
        with_alpha(rgb(0, 0, 0), THUMB_SHADOW),
    );
    canvas.circle(center, radius + 1.0, palette.border);
    canvas.circle(center, radius, WHITE);
}
