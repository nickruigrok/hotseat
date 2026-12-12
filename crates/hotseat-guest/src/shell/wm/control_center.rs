//! The Control Center: the popover of the taskbar's clock, with a month's
//! calendar in UTC, quick controls for the desktop's look and a
//! screenshot, the volume, and at its foot the memory and processor in
//! use, which open the Activity Monitor, beside Settings. A click on the
//! clock opens and closes it; a press off it, `Escape`, the Start menu, a context menu or the
//! switcher closes it, as only one of the shell's popovers is ever open.
//! Settled, it runs nothing by itself: it changes on input, and when the
//! clock turns a day; the memory and processor are read once as it opens.

use std::ops::ControlFlow;

use hotseat_proto::{ColorScheme, MouseButton, TaskbarPosition};

use super::audio::VolumeRow;
use super::popover::{POPOVER_SHADOW, rise_area};
use super::{Drag, Hit, ShellAction, WindowManager};
use crate::calendar::Month;
use crate::damage::Rect;
use crate::ui::tokens::CARD_INSET;
use crate::ui::widgets::MENU_MARGIN;

/// A day's cell in the calendar.
pub const DAY_CELL: (i32, i32) = (38, 32);
/// The calendar's header: the month's name, `Today`, and the arrows to
/// the months either side, square buttons of its height.
const HEADER: i32 = 28;
const TODAY_WIDTH: i32 = 60;
const HEADER_GAP: i32 = 4;
/// The weekdays' names over the days.
const WEEKDAYS: i32 = 22;
/// The gap between the header and the weekdays.
const BELOW_HEADER: i32 = 8;
/// The gap either side of the hairlines between the calendar and the
/// controls, and between the controls and the footer.
const SECTION_GAP: i32 = 12;
/// The quick controls' tiles' height, roomy enough for a round badge
/// beside two lines, and the gap between them and above the volume row.
const CONTROL: i32 = 48;
const CONTROL_GAP: i32 = 8;
/// The volume row's height.
const VOLUME_ROW: i32 = 36;
/// The footer: the memory and processor pill, as wide as `RAM 100% · CPU
/// 100%` and its glyph need, and Settings' square button.
const FOOTER: i32 = 28;
const ACTIVITY_WIDTH: i32 = 176;
/// The weeks the calendar shows.
const WEEKS: i32 = 6;

/// The shortest a day row shrinks to before the calendar gives way to the
/// quick controls on a very short screen.
const MIN_DAY_HEIGHT: i32 = 20;
/// The card's height with no calendar rows: quick controls, volume,
/// footer and insets.
const COMPACT_HEIGHT: i32 =
    2 * CARD_INSET + CONTROL + CONTROL_GAP + VOLUME_ROW + 2 * SECTION_GAP + 1 + FOOTER;
/// Everything in the full card besides the six day rows.
const CALENDAR_OVERHEAD: i32 =
    COMPACT_HEIGHT + HEADER + BELOW_HEADER + WEEKDAYS + 2 * SECTION_GAP + 1;

/// The Control Center's width and full height.
pub const CONTROL_CENTER_SIZE: (i32, i32) = (
    2 * CARD_INSET + 7 * DAY_CELL.0,
    CALENDAR_OVERHEAD + WEEKS * DAY_CELL.1,
);

/// What a click on the Control Center acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlPart {
    /// Shows the month before.
    PreviousMonth,
    /// Shows the month after.
    NextMonth,
    /// Shows this month.
    Today,
    /// Switches the desktop between light and dark.
    Appearance,
    /// Closes the Control Center and starts a region screenshot.
    Screenshot,
    /// Mutes the sound, or turns it back on.
    Mute,
    /// Sets the volume where it is pressed, and follows the pointer.
    Volume,
    /// Closes the Control Center and opens the Activity Monitor.
    Activity,
    /// Closes the Control Center and opens Settings.
    Settings,
}

/// The memory and processor in use, each in percent, read once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemLoad {
    /// Of the memory.
    pub memory: u8,
    /// Of the processor.
    pub cpu: u8,
}

/// The open Control Center: the month its calendar shows, and the part
/// the pointer is over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlCenter {
    month: Month,
    hovered: Option<ControlPart>,
}

impl ControlCenter {
    /// The month the calendar shows.
    #[must_use]
    pub const fn month(&self) -> Month {
        self.month
    }

    /// The part the pointer is over.
    #[must_use]
    pub const fn hovered(&self) -> Option<ControlPart> {
        self.hovered
    }

    pub(super) fn clear_hovered(&mut self, part: ControlPart) {
        if self.hovered == Some(part) {
            self.hovered = None;
        }
    }
}

/// The calendar section of the Control Center, omitted on very short
/// screens so the quick controls stay reachable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalendarLayout {
    /// The month's name and year.
    pub title: Rect,
    pub today: Rect,
    pub previous: Rect,
    pub next: Rect,
    /// The weekdays' names, Monday first.
    pub weekdays: Rect,
    /// The days, six weeks of `DAY_CELL.0 × day_height`.
    pub days: Rect,
    /// One day row's height, in `[MIN_DAY_HEIGHT, DAY_CELL.1]`.
    pub day_height: i32,
    /// The hairline's top edge, below the days.
    pub divider: i32,
}

impl CalendarLayout {
    /// The `cell`th day of the calendar's grid, week by week.
    #[must_use]
    pub fn day(&self, cell: usize) -> Rect {
        let cell = i32::try_from(cell).unwrap_or(0);
        Rect::new_clamped(
            self.days.x() + cell % 7 * DAY_CELL.0,
            self.days.y() + cell / 7 * self.day_height,
            DAY_CELL.0,
            self.day_height,
        )
    }
}

/// The Control Center's parts on the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlCenterLayout {
    /// The whole card.
    pub card: Rect,
    /// The monthly calendar, when the screen is tall enough for it.
    pub calendar: Option<CalendarLayout>,
    /// The scheme's tile, at the left of the controls' row.
    pub appearance: Rect,
    /// The screenshot's tile, beside it.
    pub screenshot: Rect,
    /// The volume, under the tiles.
    pub volume: VolumeRow,
    /// The hairline's top edge, above the footer.
    pub footer_divider: i32,
    /// The memory and processor in use, at the footer's left.
    pub activity: Rect,
    /// Settings' button, at the footer's right.
    pub settings: Rect,
}

impl ControlCenterLayout {
    /// The `layout`'s clickable parts currently shown.
    #[must_use]
    pub fn parts(&self) -> Vec<(ControlPart, Rect)> {
        let mut parts = Vec::with_capacity(9);
        if let Some(calendar) = &self.calendar {
            parts.extend([
                (ControlPart::PreviousMonth, calendar.previous),
                (ControlPart::NextMonth, calendar.next),
                (ControlPart::Today, calendar.today),
            ]);
        }
        parts.extend([
            (ControlPart::Appearance, self.appearance),
            (ControlPart::Screenshot, self.screenshot),
            (ControlPart::Mute, self.volume.mute),
            (ControlPart::Volume, self.volume.slider),
            (ControlPart::Activity, self.activity),
            (ControlPart::Settings, self.settings),
        ]);
        parts
    }

    /// The part at `x`, `y`.
    #[must_use]
    pub fn part_at(&self, x: i32, y: i32) -> Option<ControlPart> {
        self.parts()
            .into_iter()
            .find(|(_, rect)| rect.contains(x, y))
            .map(|(part, _)| part)
    }

    /// Where the part `part` is.
    #[must_use]
    pub fn part(&self, part: ControlPart) -> Rect {
        self.parts()
            .into_iter()
            .find(|&(other, _)| other == part)
            .map_or(self.card, |(_, rect)| rect)
    }

    /// Where it draws, its shadow and the room it rises through included.
    #[must_use]
    pub fn area(&self, from_above: bool) -> Rect {
        rise_area(self.card, POPOVER_SHADOW, from_above)
    }
}

impl WindowManager {
    /// The open Control Center.
    #[must_use]
    pub const fn control_center(&self) -> Option<&ControlCenter> {
        self.control_center.get()
    }

    /// The memory and processor in use, as read when the Control Center
    /// opened; `None` until read, or where they can't be.
    #[must_use]
    pub const fn system_load(&self) -> Option<SystemLoad> {
        self.system_load
    }

    /// Shows the memory and processor in use, read for the Control Center
    /// as it opened.
    pub fn set_system_load(&mut self, load: Option<SystemLoad>) {
        if self.system_load != load {
            self.system_load = load;
            self.damage_control_center();
        }
    }

    /// The open Control Center's parts.
    #[must_use]
    pub fn control_center_layout(&self) -> Option<ControlCenterLayout> {
        self.control_center.get()?;
        Some(self.control_center_card())
    }

    /// The Control Center to draw, open or fading out, its parts and how
    /// far it has risen into place.
    #[must_use]
    pub fn drawn_control_center(&self) -> Option<(&ControlCenter, ControlCenterLayout, f32)> {
        let center = self.control_center.drawn()?;
        let rise = self.control_center.rise(self.now);
        (rise > 0.0).then(|| (center, self.control_center_card(), rise))
    }

    /// The Control Center's parts: at the screen's right, just off the
    /// taskbar, above it at the foot and under it at the top. On short
    /// screens the day rows compress first, then the calendar hides so the
    /// quick controls always fit on screen.
    pub(super) fn control_center_card(&self) -> ControlCenterLayout {
        let work = self.work_area();
        let width = CONTROL_CENTER_SIZE.0;
        let available = (work.height() - 2 * MENU_MARGIN).max(0);
        let min_calendar_height = CALENDAR_OVERHEAD + WEEKS * MIN_DAY_HEIGHT;
        let day_height = (available >= min_calendar_height)
            .then(|| ((available - CALENDAR_OVERHEAD) / WEEKS).clamp(MIN_DAY_HEIGHT, DAY_CELL.1));
        let height = day_height.map_or(COMPACT_HEIGHT, |row| CALENDAR_OVERHEAD + WEEKS * row);
        let x = (work.right() - MENU_MARGIN - width).max(work.x() + MENU_MARGIN);
        let y = if self.style.taskbar == TaskbarPosition::Top {
            (work.y() + MENU_MARGIN).min((work.bottom() - height).max(work.y()))
        } else {
            (work.bottom() - MENU_MARGIN - height).max(work.y())
        };
        let left = x + CARD_INSET;
        let inner = width - 2 * CARD_INSET;
        let mut top = y + CARD_INSET;
        let calendar = day_height.map(|day_height| {
            let next = Rect::new_clamped(left + inner - HEADER, top, HEADER, HEADER);
            let previous = next.translate(-HEADER - HEADER_GAP, 0);
            let today = Rect::new_clamped(
                previous.x() - HEADER_GAP - TODAY_WIDTH,
                top,
                TODAY_WIDTH,
                HEADER,
            );
            let title = Rect::new_clamped(left, top, today.x() - HEADER_GAP - left, HEADER);
            top += HEADER + BELOW_HEADER;
            let weekdays = Rect::new_clamped(left, top, inner, WEEKDAYS);
            top += WEEKDAYS;
            let days = Rect::new_clamped(left, top, inner, WEEKS * day_height);
            top += days.height() + SECTION_GAP;
            let divider = top;
            top += 1 + SECTION_GAP;
            CalendarLayout {
                title,
                today,
                previous,
                next,
                weekdays,
                days,
                day_height,
                divider,
            }
        });
        let control = (inner - CONTROL_GAP) / 2;
        let appearance = Rect::new_clamped(left, top, control, CONTROL);
        let screenshot = Rect::new_clamped(
            appearance.right() + CONTROL_GAP,
            top,
            left + inner - appearance.right() - CONTROL_GAP,
            CONTROL,
        );
        top += CONTROL + CONTROL_GAP;
        let volume = VolumeRow::new(Rect::new_clamped(left, top, inner, VOLUME_ROW));
        top += VOLUME_ROW + SECTION_GAP;
        let footer_divider = top;
        top += 1 + SECTION_GAP;
        let activity = Rect::new_clamped(left, top, ACTIVITY_WIDTH.min(inner - FOOTER), FOOTER);
        let settings = Rect::new_clamped(left + inner - FOOTER, top, FOOTER, FOOTER);
        ControlCenterLayout {
            card: Rect::new_clamped(x, y, width, height),
            calendar,
            appearance,
            screenshot,
            volume,
            footer_divider,
            activity,
            settings,
        }
    }

    /// The day it is, counted from 1 January 1970, in UTC.
    #[must_use]
    pub const fn today(&self) -> i64 {
        self.today
    }

    /// The Control Center's part held down while the pointer is on it,
    /// which looks pressed.
    #[must_use]
    pub fn pressed_control(&self) -> Option<ControlPart> {
        let Some(Drag::Control(part)) = self.drag else {
            return None;
        };
        let (x, y) = self.pointer;
        (self.control_center_layout()?.part_at(x, y) == Some(part)).then_some(part)
    }

    /// A click on the clock: opens the Control Center at this month,
    /// asking for the memory and processor in use to be read once, or
    /// closes it when open.
    pub(super) fn toggle_control_center(&mut self) {
        if self.control_center.is_open() {
            self.close_control_center();
            return;
        }
        self.dismiss_switcher();
        self.close_launcher_menu();
        self.close_context_menu();
        self.close_task_preview();
        self.damage_control_center();
        self.control_center.open(ControlCenter {
            month: Month::of(self.today),
            hovered: None,
        });
        let (x, y) = self.pointer;
        self.hover_control_center(x, y);
        self.system_load = None;
        self.defer_action(Some(ShellAction::SampleSystemLoad));
        self.damage_control_center();
        self.damage_clock();
    }

    /// Closes the Control Center, which fades out from the next tick, and
    /// lets go of what of it is held.
    pub(super) fn close_control_center(&mut self) {
        if matches!(self.drag, Some(Drag::Control(_) | Drag::VolumeSlider)) {
            self.drag = None;
        }
        if self.control_center.is_open() {
            self.damage_control_center();
            self.control_center.close(self.now);
            self.damage_control_center();
            self.damage_clock();
        }
    }

    /// The interactive part of the open Control Center under `x`, `y`,
    /// omitting controls locked by the host.
    pub(super) fn control_center_part_at(&self, x: i32, y: i32) -> Option<ControlPart> {
        let part = self.control_center_layout()?.part_at(x, y)?;
        if part == ControlPart::Appearance && self.locked.mode {
            return None;
        }
        Some(part)
    }

    /// Lights the part under `x`, `y`.
    pub(super) fn hover_control_center(&mut self, x: i32, y: i32) {
        let hovered = self.control_center_part_at(x, y);
        if let Some(center) = self.control_center.get_mut()
            && center.hovered != hovered
        {
            center.hovered = hovered;
            self.damage_control_center();
        }
    }

    /// A press on `hit` while the Control Center is open: on it, it takes
    /// the press; with the primary button the mute button and the slider
    /// act at once, the slider then following the pointer until it is let
    /// go, and the other parts act on release over them. A click on the
    /// clock leaves it for the clock to close; anywhere else, it closes,
    /// and the press goes on to do what it does.
    pub(super) fn press_control_center(
        &mut self,
        hit: Hit,
        (x, y): (i32, i32),
        button: MouseButton,
    ) -> ControlFlow<Option<ShellAction>> {
        if self.control_center_layout().is_none() {
            return ControlFlow::Continue(());
        }
        match hit {
            Hit::ControlCenter => {
                if button != MouseButton::Left {
                    return ControlFlow::Break(None);
                }
                ControlFlow::Break(match self.control_center_part_at(x, y) {
                    Some(ControlPart::Mute) => self.toggle_mute(),
                    Some(ControlPart::Volume) => {
                        self.drag = Some(Drag::VolumeSlider);
                        // The thumb lifts as it is held, even pressed
                        // where the volume already is.
                        self.damage_control_center();
                        self.slide_volume(x)
                    }
                    Some(part) => {
                        self.drag = Some(Drag::Control(part));
                        self.damage_control_center();
                        None
                    }
                    None => None,
                })
            }
            Hit::Clock if button == MouseButton::Left => ControlFlow::Continue(()),
            _ => {
                self.close_control_center();
                ControlFlow::Continue(())
            }
        }
    }

    /// A key while the Control Center is open: `Escape` closes it, the
    /// arrows nudge the volume and `M` mutes it or turns it back on. The
    /// rest go on.
    pub(super) fn control_center_key(&mut self, code: &str) -> ControlFlow<Option<ShellAction>> {
        match code {
            "Escape" => {
                self.close_control_center();
                ControlFlow::Break(None)
            }
            "ArrowLeft" | "ArrowDown" => ControlFlow::Break(self.nudge_volume(-1)),
            "ArrowRight" | "ArrowUp" => ControlFlow::Break(self.nudge_volume(1)),
            "KeyM" => ControlFlow::Break(self.toggle_mute()),
            _ => ControlFlow::Continue(()),
        }
    }

    /// Lets go of `part`, held down: released over it, it acts.
    pub(super) fn release_control(
        &mut self,
        part: ControlPart,
        x: i32,
        y: i32,
    ) -> Option<ShellAction> {
        self.damage_control_center();
        self.hover_control_center(x, y);
        if self.control_center_part_at(x, y) != Some(part) {
            return None;
        }
        match part {
            ControlPart::PreviousMonth | ControlPart::NextMonth | ControlPart::Today => {
                let today = Month::of(self.today);
                if let Some(center) = self.control_center.get_mut() {
                    center.month = match part {
                        ControlPart::PreviousMonth => center.month.previous(),
                        ControlPart::NextMonth => center.month.next(),
                        _ => today,
                    };
                }
                None
            }
            ControlPart::Appearance => Some(ShellAction::SetColorScheme(match self.theme.mode() {
                ColorScheme::Light => ColorScheme::Dark,
                ColorScheme::Dark => ColorScheme::Light,
            })),
            ControlPart::Screenshot => {
                self.begin_region_screenshot();
                None
            }
            ControlPart::Activity => {
                self.close_control_center();
                Some(ShellAction::OpenActivityMonitor)
            }
            ControlPart::Settings => {
                self.close_control_center();
                Some(ShellAction::OpenSettings)
            }
            // They act as they are pressed.
            ControlPart::Mute | ControlPart::Volume => None,
        }
    }

    /// The clock turned to the day `today`: an open calendar marks it, and
    /// shows its month if it showed the one before.
    pub(super) fn set_today(&mut self, today: i64) {
        if self.today == today {
            return;
        }
        let before = Month::of(self.today);
        self.today = today;
        if let Some(center) = self.control_center.get_mut() {
            if center.month == before {
                center.month = Month::of(today);
            }
            self.damage_control_center();
        }
    }

    /// Redraws the Control Center, open or fading out, its shadow and the
    /// room it rises through included, leaving its frosted glass as it
    /// was: with the whole taskbar when it reaches onto it, as for the
    /// Start menu.
    pub(super) fn damage_control_center(&mut self) {
        if self.control_center.drawn().is_some() {
            let card = self.control_center_card().card;
            self.damage_card(card);
        }
    }

    /// Redraws the clock, whose look follows the Control Center.
    fn damage_clock(&mut self) {
        if let Some(clock) = self.taskbar_layout().and_then(|layout| layout.clock) {
            self.damage.add(clock);
        }
    }
}
