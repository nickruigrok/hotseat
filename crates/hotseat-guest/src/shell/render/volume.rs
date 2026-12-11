//! The volume popover, over the windows on the popups' frosted glass: the
//! mute button at its left, the slider, its track filled in the accent up
//! to a raised thumb, and the volume in percent at its right, in figures of
//! one width so nothing moves as it changes. It rises off the taskbar as
//! it fades in, and sinks as it fades out.

use tiny_skia::Pixmap;

use super::{Canvas, PopupGlass, Shadow, draw_popup, draw_risen};
use crate::damage::Rect;
use crate::shell::to_f32;
use crate::shell::wm::{
    VOLUME_THUMB, VOLUME_TRACK, VolumeLayout, VolumePart, VolumePopover, WindowManager,
};
use crate::ui::draw::{BODY, LabelCache, WHITE, rgb, with_alpha};
use crate::ui::tokens::CONTROL_RADIUS;

/// How dark the thumb's shadow is, and how far below it it falls.
const THUMB_SHADOW: u8 = 48;
const THUMB_DROP: f32 = 1.0;
/// How much larger the thumb grows while hovered or held.
const THUMB_LIFT: f32 = 1.0;
/// How faint the track is past the thumb.
const TRACK_ALPHA: u8 = 60;

/// The volume popover, open or fading out.
pub(super) fn draw_volume(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    shadow: Option<&Shadow>,
    glass: &mut PopupGlass,
    labels: &mut LabelCache,
) {
    let Some((popover, layout, rise)) = wm.drawn_volume() else {
        return;
    };
    if !canvas.visible(layout.area(wm.popovers_from_above())) {
        return;
    }
    let behind = glass.get(canvas, layout.card);
    draw_risen(canvas, wm, rise, |canvas| {
        draw_card(canvas, wm, popover, &layout, (shadow, behind), labels);
    });
}

/// The popover's card and all on it, where it rests.
fn draw_card(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    popover: &VolumePopover,
    layout: &VolumeLayout,
    (shadow, behind): (Option<&Shadow>, Option<&(Pixmap, Rect)>),
    labels: &mut LabelCache,
) {
    let palette = canvas.palette;
    draw_popup(canvas, &palette, layout.card, shadow, behind);

    let radii = [to_f32(CONTROL_RADIUS); 4];
    if popover.hovered() == Some(VolumePart::Mute) {
        canvas.fill_round(layout.mute, radii, palette.hover);
    }
    let silent = wm.is_silent();
    let ink = if silent {
        palette.text_muted
    } else {
        palette.text
    };
    let mute = layout.mute;
    canvas.glyph(
        wm.audio_glyph(),
        (mute.x() + mute.width() / 2, mute.y() + mute.height() / 2),
        ink,
    );

    draw_slider(canvas, wm, popover, layout);

    let percent = format!("{}%", if wm.is_muted() { 0 } else { wm.volume() });
    if let Some(label) = labels.get(&percent, BODY.tabular(), ink, layout.percent.width()) {
        let rect = layout.percent;
        canvas.label_centered(
            label,
            rect.right() - label.width(),
            rect.y() + rect.height() / 2,
        );
    }
}

/// The slider: the track, faint past the thumb and in the accent up to
/// it, and the thumb, white in a hairline ring over a soft shadow, grown
/// a little while hovered or held.
fn draw_slider(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    popover: &VolumePopover,
    layout: &VolumeLayout,
) {
    let palette = canvas.palette;
    let track = layout.track;
    let middle = track.y() + track.height() / 2;
    let heard = if wm.is_muted() { 0 } else { wm.volume() };
    let thumb = layout.thumb_x(heard);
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

    let lifted = popover.hovered() == Some(VolumePart::Slider) || wm.is_dragging_volume();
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
