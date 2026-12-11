//! The Control Center, over the windows on the popups' frosted glass: a
//! month's calendar, today ringed in the accent, the quick controls under
//! a hairline, and the mode and screen size at its foot. Its buttons light
//! when hovered and darken while held, as the shell's other buttons do.

use tiny_skia::ColorU8;

use super::{Canvas, PopupGlass, Shadow, draw_popup, mode_name};
use crate::calendar::{Month, WEEKDAY_NAMES};
use crate::damage::Rect;
use crate::shell::wm::{
    CalendarLayout, ControlCenter, ControlCenterLayout, ControlPart, MODE_DOT, WindowManager,
};
use crate::shell::{TextStyle, to_f32};
use crate::ui::draw::{BODY, CAPTION, HEADING, Label, LabelCache, STRONG, with_alpha};
use crate::ui::icons::{Direction, Glyph};
use crate::ui::tokens::CONTROL_RADIUS;

/// The accent ring under today's number.
const TODAY_RADIUS: f32 = 13.0;
/// How faint the days of the months either side are.
const OTHER_MONTH_ALPHA: u8 = 110;
/// The tint of a control that is on.
const ON_TINT: u8 = 36;
/// A glyph's room before a control's label.
const GLYPH_ROOM: i32 = 20;

/// The open Control Center.
pub(super) fn draw_control_center(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    shadow: Option<&Shadow>,
    glass: &mut PopupGlass,
    labels: &mut LabelCache,
) {
    let (Some(center), Some(layout)) = (wm.control_center(), wm.control_center_layout()) else {
        return;
    };
    if !canvas.visible(layout.area()) {
        return;
    }
    let palette = canvas.palette;
    let behind = glass.get(canvas, layout.card);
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
    draw_controls(canvas, wm, center, &layout, labels);
    draw_footer(canvas, wm, &layout, labels);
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
    flat_button(canvas, calendar.today, lit(ControlPart::Today), false);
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
        flat_button(canvas, rect, lit(part), false);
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
/// is `today`, faint when it is in a month either side.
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
    let color = if day == today {
        let middle = (
            to_f32(rect.x()) + to_f32(rect.width()) / 2.0,
            to_f32(rect.y()) + to_f32(rect.height()) / 2.0,
        );
        canvas.circle(middle, radius, palette.accent);
        palette.on_accent
    } else if month.contains(day) {
        palette.text
    } else {
        with_alpha(palette.text_muted, OTHER_MONTH_ALPHA)
    };
    let style = if day == today { STRONG } else { BODY };
    text(
        canvas,
        labels,
        &number.to_string(),
        rect,
        (style.tabular(), color),
        true,
    );
}

/// The quick controls: the scheme, the sound and a screenshot.
fn draw_controls(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    center: &ControlCenter,
    layout: &ControlCenterLayout,
    labels: &mut LabelCache,
) {
    let palette = canvas.palette;
    let (scheme, glyph) = if palette.dark {
        ("Dark", Glyph::Moon)
    } else {
        ("Light", Glyph::Sun)
    };
    let audio_on = !wm.is_muted();
    let audio = if audio_on { "Audio On" } else { "Muted" };
    for (part, label, glyph, on) in [
        (ControlPart::Appearance, scheme, Some(glyph), false),
        (ControlPart::Audio, audio, None, audio_on),
        (ControlPart::Screenshot, "Screenshot", None, false),
    ] {
        let rect = layout.part(part);
        flat_button(canvas, rect, lit(wm, center, part), true);
        if on {
            canvas.fill_round(
                rect,
                [to_f32(CONTROL_RADIUS); 4],
                with_alpha(palette.accent, ON_TINT),
            );
        }
        let color = if on { palette.accent } else { palette.text };
        let Some(glyph) = glyph else {
            text(canvas, labels, label, rect, (STRONG, color), true);
            continue;
        };
        let width = labels
            .get(label, STRONG, color, (rect.width() - GLYPH_ROOM).max(1))
            .map_or(0, Label::width);
        let left = (rect.x() + (rect.width() - GLYPH_ROOM - width) / 2).max(rect.x());
        canvas.glyph(
            glyph,
            (left + GLYPH_ROOM / 2 - 2, rect.y() + rect.height() / 2),
            color,
        );
        let room = Rect::new_clamped(left + GLYPH_ROOM, rect.y(), width, rect.height());
        text(canvas, labels, label, room, (STRONG, color), false);
    }
}

/// Who drives, beside their mode's dot, and the screen's size.
fn draw_footer(
    canvas: &mut Canvas<'_>,
    wm: &WindowManager,
    layout: &ControlCenterLayout,
    labels: &mut LabelCache,
) {
    let palette = canvas.palette;
    let footer = layout.footer;
    let middle = footer.y() + footer.height() / 2;
    let dot = MODE_DOT / 2;
    canvas.circle(
        (to_f32(footer.x() + dot), to_f32(middle)),
        to_f32(MODE_DOT) / 2.0,
        palette.mode_color(wm.mode()),
    );
    let name = Rect::new_clamped(
        footer.x() + MODE_DOT + 6,
        footer.y(),
        footer.width() / 2,
        footer.height(),
    );
    text(
        canvas,
        labels,
        mode_name(wm.mode()),
        name,
        (CAPTION, palette.text_muted),
        false,
    );
    let (width, height) = wm.size();
    let size = format!("{width} × {height}");
    let Some(label) = labels.get(
        &size,
        CAPTION.tabular(),
        palette.text_muted,
        footer.width() / 2,
    ) else {
        return;
    };
    canvas.label_centered(label, footer.right() - label.width(), middle);
}

/// Whether `part` is lit, and whether it is held down.
fn lit(wm: &WindowManager, center: &ControlCenter, part: ControlPart) -> (bool, bool) {
    (
        center.hovered() == Some(part),
        wm.pressed_control() == Some(part),
    )
}

/// A button's face at `rect`: raised on the card with a hairline edge when
/// `raised`, else flat; lit when hovered, darker while held.
fn flat_button(
    canvas: &mut Canvas<'_>,
    rect: Rect,
    (hovered, pressed): (bool, bool),
    raised: bool,
) {
    let palette = canvas.palette;
    let radii = [to_f32(CONTROL_RADIUS); 4];
    if raised {
        canvas.fill_round(rect, radii, with_alpha(palette.card, 200));
        canvas.outline(rect, radii, 1.0, palette.border);
    }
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
