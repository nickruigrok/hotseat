//! The Control Center, over the windows on the popups' frosted glass: a
//! month's calendar, today ringed in the accent, the quick controls under
//! a hairline as tiles, a round badge beside a name and a state, the
//! volume row, and at its foot under another hairline the memory and
//! processor in use, which open Activity Monitor, and Settings' gear. Its
//! buttons light when hovered and darken while held, as the shell's other
//! buttons do; its tiles brighten when hovered. It rises off the taskbar
//! as it fades in, and sinks as it fades out.

use tiny_skia::{ColorU8, Pixmap};

use super::volume::draw_volume_row;
use super::{Canvas, PopupGlass, Shadow, draw_popup, draw_risen};
use crate::calendar::{Month, WEEKDAY_NAMES};
use crate::damage::Rect;
use crate::shell::wm::{
    CalendarLayout, ControlCenter, ControlCenterLayout, ControlPart, WindowManager,
};
use crate::shell::{TextStyle, to_f32};
use crate::ui::draw::{BODY, CAPTION, HEADING, LabelCache, STRONG, WHITE, with_alpha};
use crate::ui::icons::{Direction, Glyph};
use crate::ui::tokens::{CARD_RADIUS, CONTROL_RADIUS};

/// The accent ring under today's number.
const TODAY_RADIUS: f32 = 13.0;
/// How faint the days of the months either side are.
const OTHER_MONTH_ALPHA: u8 = 110;
/// A tile's round badge, its inset from the tile's left, and the gap
/// before its words.
const BADGE: i32 = 28;
const BADGE_INSET: i32 = 10;
const BADGE_GAP: i32 = 9;
/// A tile's name, and its state under it, their capitals centered this
/// far above and below its middle.
const TILE_NAME: TextStyle = TextStyle::new(12.0, 600);
const TILE_STATE: TextStyle = TextStyle::new(11.0, 400);
const NAME_RISE: i32 = 7;
const STATE_DROP: i32 = 6;
/// A tile's white wash at rest and hovered, and its hairline's sheen, in
/// the light scheme and the dark: a step up from the card, lighter still
/// under the pointer.
const TILE_WASH: [(u8, u8); 2] = [(150, 215), (16, 28)];
const TILE_SHEEN: [u8; 2] = [190, 22];
/// A badge's tint off: of the text, in the light scheme and the dark; of
/// the accent, hovered and held.
const BADGE_TINT: [u8; 2] = [18, 30];
const BADGE_ACCENT_TINT: (u8, u8) = (46, 72);
/// The footer's glyphs' side, their inset from a button's left, and the
/// gap before the words.
const GLYPH: i32 = 16;
const FOOTER_INSET: i32 = 6;
const FOOTER_GAP: i32 = 6;

/// The Control Center, open or fading out.
pub(super) fn draw_control_center(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    shadow: Option<&Shadow>,
    glass: &mut PopupGlass,
    labels: &mut LabelCache,
) {
    let Some((center, layout, rise)) = wm.drawn_control_center() else {
        return;
    };
    if !canvas.visible(layout.area(wm.popovers_from_above())) {
        return;
    }
    let behind = glass.get(canvas, layout.card);
    draw_risen(canvas, wm, rise, |canvas| {
        draw_card(canvas, wm, center, &layout, (shadow, behind), labels);
    });
}

/// The Control Center's card and all on it, where it rests.
fn draw_card(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    center: &ControlCenter,
    layout: &ControlCenterLayout,
    (shadow, behind): (Option<&Shadow>, Option<&(Pixmap, Rect)>),
    labels: &mut LabelCache,
) {
    let palette = canvas.palette;
    draw_popup(canvas, &palette, layout.card, shadow, behind);
    if let Some(calendar) = &layout.calendar {
        draw_calendar(canvas, wm, center, calendar, labels);
        let divider = Rect::new_clamped(
            calendar.days.x(),
            calendar.divider,
            calendar.days.width(),
            1,
        );
        canvas.fill_rect(divider, palette.border);
    }
    draw_controls(canvas, wm, center, layout, labels);
    let lifted = center.hovered() == Some(ControlPart::Volume) || wm.is_dragging_volume();
    let mute = lit(wm, center, ControlPart::Mute);
    draw_volume_row(canvas, wm, &layout.volume, (mute, lifted), labels);
    let divider = Rect::new_clamped(
        layout.appearance.x(),
        layout.footer_divider,
        layout.screenshot.right() - layout.appearance.x(),
        1,
    );
    canvas.fill_rect(divider, palette.border);
    draw_footer(canvas, wm, center, layout, labels);
}

/// The month's name, its buttons, the weekdays and the days.
fn draw_calendar(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    center: &ControlCenter,
    calendar: &CalendarLayout,
    labels: &mut LabelCache,
) {
    let palette = canvas.palette;
    let month = center.month();
    text(
        canvas,
        labels,
        &month.label(),
        calendar.title,
        (HEADING, palette.text),
        false,
    );
    let lit = |part| lit(wm, center, part);
    flat_button(canvas, calendar.today, lit(ControlPart::Today));
    text(
        canvas,
        labels,
        "Today",
        calendar.today,
        (STRONG, palette.text),
        true,
    );
    for (part, rect, direction) in [
        (
            ControlPart::PreviousMonth,
            calendar.previous,
            Direction::Left,
        ),
        (ControlPart::NextMonth, calendar.next, Direction::Right),
    ] {
        flat_button(canvas, rect, lit(part));
        let middle = (rect.x() + rect.width() / 2, rect.y() + rect.height() / 2);
        canvas.glyph(Glyph::Chevron(direction), middle, palette.text);
    }

    for (column, name) in (0..).zip(WEEKDAY_NAMES) {
        let rect = calendar.day(column);
        let rect = Rect::new_clamped(
            rect.x(),
            calendar.weekdays.y(),
            rect.width(),
            calendar.weekdays.height(),
        );
        let short = name.get(..2).unwrap_or(name);
        text(
            canvas,
            labels,
            short,
            rect,
            (CAPTION, palette.text_muted),
            true,
        );
    }
    let today = wm.today();
    let radius = (to_f32(calendar.day_height) / 2.0 - 2.0).clamp(8.0, TODAY_RADIUS);
    for (cell, day) in month.grid().into_iter().enumerate() {
        let rect = calendar.day(cell);
        if !canvas.visible(rect) {
            continue;
        }
        draw_day(canvas, labels, month, (day, today), rect, radius);
    }
}

/// The day `day` in `month`'s grid at `rect`: ringed in the accent when it
/// is `today`, the ring centered on its number's ink, faint when it is in
/// a month either side.
fn draw_day(
    canvas: &mut Canvas<'_>,
    labels: &mut LabelCache,
    month: Month,
    (day, today): (i64, i64),
    rect: Rect,
    radius: f32,
) {
    let palette = canvas.palette;
    let (_, _, number) = crate::calendar::civil_from_days(day);
    let (style, color) = if day == today {
        (STRONG, palette.on_accent)
    } else if month.contains(day) {
        (BODY, palette.text)
    } else {
        (BODY, with_alpha(palette.text_muted, OTHER_MONTH_ALPHA))
    };
    let Some(label) = labels.get(&number.to_string(), style.tabular(), color, rect.width()) else {
        return;
    };
    let x = rect.x() + (rect.width() - label.width()) / 2;
    let middle = rect.y() + rect.height() / 2;
    if day == today
        && let Some(ink) = canvas.label_ink_center(label, x, middle)
    {
        canvas.circle(ink, radius, palette.accent);
    }
    canvas.label_centered(label, x, middle);
}

/// The quick controls, side by side as tiles: the scheme, its badge the
/// accent behind the Moon when dark and a soft tint behind the Sun when
/// light, and a screenshot of a region; each badge's tint warms to the
/// accent under the pointer.
fn draw_controls(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    center: &ControlCenter,
    layout: &ControlCenterLayout,
    labels: &mut LabelCache,
) {
    let dark = canvas.palette.dark;
    let (glyph, state) = if dark {
        (Glyph::Moon, "Dark")
    } else {
        (Glyph::Sun, "Light")
    };
    let mode_locked = wm.locked().mode;
    for (part, glyph, (name, state), on, disabled) in [
        (
            ControlPart::Appearance,
            glyph,
            ("Appearance", state),
            dark,
            mode_locked,
        ),
        (
            ControlPart::Screenshot,
            Glyph::Screenshot,
            ("Screenshot", "Region"),
            false,
            false,
        ),
    ] {
        draw_tile(
            canvas,
            labels,
            layout.part(part),
            if disabled {
                (false, false)
            } else {
                lit(wm, center, part)
            },
            (glyph, on),
            (name, state),
            disabled,
        );
    }
}

/// A quick control's tile at `rect`: a washed card with a hairline sheen,
/// brighter when hovered and darker while held; its round badge with
/// `glyph`, the accent's when `on`; its `name` over its `state`.
fn draw_tile(
    canvas: &mut Canvas<'_>,
    labels: &mut LabelCache,
    rect: Rect,
    (hovered, pressed): (bool, bool),
    (glyph, on): (Glyph, bool),
    (name, state): (&str, &str),
    disabled: bool,
) {
    let palette = canvas.palette;
    let scheme = usize::from(palette.dark);
    let radii = [to_f32(CARD_RADIUS); 4];
    let (resting, lifted) = TILE_WASH[scheme];
    let wash = if hovered && !pressed { lifted } else { resting };
    canvas.fill_round(rect, radii, with_alpha(WHITE, wash));
    if pressed {
        canvas.fill_round(rect, radii, palette.pressed);
    }
    canvas.outline(rect, radii, 1.0, with_alpha(WHITE, TILE_SHEEN[scheme]));

    let middle = rect.y() + rect.height() / 2;
    let badge = (rect.x() + BADGE_INSET + BADGE / 2, middle);
    let (fill, ink) = if disabled {
        (
            if on {
                with_alpha(palette.accent, 110)
            } else {
                with_alpha(palette.text, BADGE_TINT[scheme] / 2)
            },
            with_alpha(if on { palette.on_accent } else { palette.text }, 120),
        )
    } else if on {
        (palette.accent, palette.on_accent)
    } else if pressed {
        (
            with_alpha(palette.accent, BADGE_ACCENT_TINT.1),
            palette.text,
        )
    } else if hovered {
        (
            with_alpha(palette.accent, BADGE_ACCENT_TINT.0),
            palette.text,
        )
    } else {
        (with_alpha(palette.text, BADGE_TINT[scheme]), palette.text)
    };
    canvas.circle(
        (to_f32(badge.0), to_f32(badge.1)),
        to_f32(BADGE) / 2.0,
        fill,
    );
    canvas.glyph(glyph, badge, ink);

    let left = rect.x() + BADGE_INSET + BADGE + BADGE_GAP;
    let room = rect.right() - BADGE_INSET - left;
    let (name_color, state_color) = if disabled {
        (
            with_alpha(palette.text, 120),
            with_alpha(palette.text_muted, 120),
        )
    } else {
        (palette.text, palette.text_muted)
    };
    for (words, style, color, y) in [
        (name, TILE_NAME, name_color, middle - NAME_RISE),
        (state, TILE_STATE, state_color, middle + STATE_DROP),
    ] {
        if let Some(label) = labels.get(words, style, color, room) {
            canvas.label_centered(label, left, y);
        }
    }
}

/// The footer: the memory and processor in use, read as the Control
/// Center opened, behind the activity glyph as a flat button that opens
/// Activity Monitor, and Settings' gear at the right.
fn draw_footer(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    center: &ControlCenter,
    layout: &ControlCenterLayout,
    labels: &mut LabelCache,
) {
    let palette = canvas.palette;
    let activity = layout.activity;
    flat_button(canvas, activity, lit(wm, center, ControlPart::Activity));
    let middle = activity.y() + activity.height() / 2;
    let glyph_x = activity.x() + FOOTER_INSET + GLYPH / 2;
    canvas.glyph(Glyph::Activity, (glyph_x, middle), palette.text_muted);
    let words = wm.system_load().map_or_else(
        || "Activity Monitor".to_owned(),
        |load| format!("RAM {}% · CPU {}%", load.memory, load.cpu),
    );
    let left = activity.x() + FOOTER_INSET + GLYPH + FOOTER_GAP;
    let room = activity.right() - FOOTER_INSET - left;
    if let Some(label) = labels.get(&words, CAPTION.tabular(), palette.text_muted, room) {
        canvas.label_centered(label, left, middle);
    }

    let settings = layout.settings;
    flat_button(canvas, settings, lit(wm, center, ControlPart::Settings));
    canvas.glyph(
        Glyph::Settings,
        (
            settings.x() + settings.width() / 2,
            settings.y() + settings.height() / 2,
        ),
        palette.text_muted,
    );
}

/// Whether `part` is lit, and whether it is held down.
fn lit(wm: &WindowManager, center: &ControlCenter, part: ControlPart) -> (bool, bool) {
    (
        center.hovered() == Some(part),
        wm.pressed_control() == Some(part),
    )
}

/// A flat button's face at `rect`: lit when hovered, darker while held.
fn flat_button(canvas: &mut Canvas<'_>, rect: Rect, (hovered, pressed): (bool, bool)) {
    let palette = canvas.palette;
    let radii = [to_f32(CONTROL_RADIUS); 4];
    if pressed {
        canvas.fill_round(rect, radii, palette.pressed);
    } else if hovered {
        canvas.fill_round(rect, radii, palette.hover);
    }
}

/// `text` in `style` and `color`, centered vertically in `rect`, from its
/// left edge or centered in it too.
fn text(
    canvas: &mut Canvas<'_>,
    labels: &mut LabelCache,
    text: &str,
    rect: Rect,
    (style, color): (TextStyle, ColorU8),
    center: bool,
) {
    let Some(label) = labels.get(text, style, color, rect.width()) else {
        return;
    };
    let x = if center {
        rect.x() + (rect.width() - label.width()) / 2
    } else {
        rect.x()
    };
    canvas.label_centered(label, x, rect.y() + rect.height() / 2);
}
