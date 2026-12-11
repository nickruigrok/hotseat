//! Clarity, the OS's design language, as numbers: the one source of the
//! radii, spacing and sizes the shell and every built-in app share.
//!
//! Radii are concentric: a part inset by `d` inside a parent of radius `r`
//! has radius `r - d`, so nested corners stay parallel. A titlebar button
//! sits [`TITLEBAR_BUTTON_INSET`] inside a window's corner, and its
//! [`CONTROL_RADIUS`] plus that inset is the [`WINDOW_RADIUS`]; a
//! segmented control's thumb sits [`SEGMENT_INSET`] inside its track.

use std::time::Duration;

/// How soon a second click must follow the first to make a double click,
/// and how far from it, in pixels either way, on the desktop and in Files
/// alike.
pub const DOUBLE_CLICK: Duration = Duration::from_millis(500);
pub const DOUBLE_CLICK_SLOP: i32 = 4;
/// How far a context menu rises into place as it fades in.
pub const MENU_RISE: i32 = 4;

/// A floating window's corners, when the theme sets none.
pub const WINDOW_RADIUS: i32 = 12;
/// Popups: the Start menu and the switcher.
pub const POPUP_RADIUS: i32 = 14;
/// Cards, and tiles inside popups.
pub const CARD_RADIUS: i32 = 10;
/// Taskbar items, sidebar entries and search fields.
pub const PILL_RADIUS: i32 = 8;
/// Buttons, titlebar buttons, segmented tracks and thumbnails.
pub const CONTROL_RADIUS: i32 = 6;
/// How far a segmented control's thumb sits inside its track...
pub const SEGMENT_INSET: i32 = 2;
/// ...and so its corners.
pub const SEGMENT_THUMB_RADIUS: i32 = CONTROL_RADIUS - SEGMENT_INSET;
/// The top-left corner of a window's content sheet beside a sidebar.
pub const SHEET_RADIUS: i32 = 10;

/// A window's titlebar.
pub const TITLEBAR_HEIGHT: i32 = 40;
/// A titlebar button's side, and its inset from the frame's top and side.
pub const TITLEBAR_BUTTON: i32 = 28;
pub const TITLEBAR_BUTTON_INSET: i32 = (TITLEBAR_HEIGHT - TITLEBAR_BUTTON) / 2;
/// A titlebar's app icon, its inset from the frame's left edge, and the
/// gap before the title.
pub const TITLEBAR_ICON: i32 = 16;
pub const TITLEBAR_ICON_INSET: i32 = 12;
pub const TITLEBAR_ICON_GAP: i32 = 8;
/// A built-in app's sidebar.
pub const SIDEBAR_WIDTH: i32 = 200;
/// The page's padding inside a content sheet.
pub const PAGE_PADDING: i32 = 24;
/// A card's inner padding.
pub const CARD_INSET: i32 = 16;
/// A card row with a title, and with a description under it.
pub const ROW_HEIGHT: i32 = 48;
pub const TALL_ROW_HEIGHT: i32 = 56;
/// Buttons and segmented controls.
pub const CONTROL_HEIGHT: i32 = 30;
/// A built-in viewer's toolbar, its square buttons, and their inset from
/// its ends.
pub const TOOLBAR_HEIGHT: i32 = 40;
pub const TOOL_BUTTON: i32 = 28;
pub const TOOLBAR_INSET: i32 = 8;

/// Where a bar's items line up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarAlign {
    /// From the bar's start: the launcher, then the windows.
    Start,
}

/// A taskbar's shape: docked along an edge with `margin` and `radius` 0,
/// or floating clear of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BarSpec {
    /// The bar's height.
    pub height: i32,
    /// Its gap to the screen's edges.
    pub margin: i32,
    /// Its corners.
    pub radius: i32,
    /// The side of the launcher, of a window button's height, and of a
    /// compact window button.
    pub item: i32,
    /// An item's corners.
    pub item_radius: i32,
    /// The gap between window buttons.
    pub gap: i32,
    /// The items' inset from the bar's ends, and the gap after the
    /// launcher and before the status pill.
    pub edge: i32,
    /// Where the items line up.
    pub align: BarAlign,
}

impl BarSpec {
    /// Clarity's bar: full width, docked.
    pub const CLARITY: Self = Self {
        height: 48,
        margin: 0,
        radius: 0,
        item: 36,
        item_radius: PILL_RADIUS,
        gap: 4,
        edge: 8,
        align: BarAlign::Start,
    };
}
