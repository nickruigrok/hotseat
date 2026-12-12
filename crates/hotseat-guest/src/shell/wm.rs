//! A classic stacking window manager: floating windows with
//! titlebars, a taskbar with a searchable Start menu, edge snapping,
//! `Alt+Tab` and the usual keyboard shortcuts, so a person taking over
//! finds their way at once.
//!
//! It owns layout and interaction only. It records exactly which screen
//! rectangles changed; [`super::ShellRenderer`] redraws just those. The
//! desktop's icons and the shell's context menus are in [`desktop`]; the
//! taskbar's app buttons, its menus and `Show desktop` in [`taskbar`], and
//! the previews of their windows in [`task_preview`]; the clock's popover
//! in [`control_center`], its sound in [`audio`]; screenshots in
//! [`screenshot`].

mod audio;
mod control_center;
mod desktop;
mod popover;
mod screenshot;
mod task_preview;
mod taskbar;

use std::collections::HashSet;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hotseat_proto::{
    ColorScheme, InputEvent, MouseButton, SeatMode, TaskbarPosition, Theme, WindowChrome,
    WindowControlsPosition,
};
use tiny_skia::Pixmap;

pub use self::audio::{PERCENT_ROOM, VOLUME_THUMB, VOLUME_TRACK, VolumeRow};
pub use self::control_center::{
    CONTROL_CENTER_SIZE, CalendarLayout, ControlCenter, ControlCenterLayout, ControlPart, DAY_CELL,
    SystemLoad,
};
pub use self::desktop::{
    Cell, ContextMenu, DESKTOP_ICON, DESKTOP_ICON_TOP, DESKTOP_LABEL, DESKTOP_LABEL_TOP,
    DESKTOP_LINE, DESKTOP_TILE_HEIGHT, DESKTOP_TILE_WIDTH, DesktopDrop, DragGhost, DropMark,
    GHOST_EXTENT, MenuCommand, MenuLine, RENAME_PADDING, SortKey, Submenu,
};
pub use self::popover::{POPOVER_RISE, rise_area, rise_offset};
use self::popover::{POPOVER_SHADOW, Popover, Rise};
pub use self::screenshot::{MIN_REGION, REGION_BADGE_HEIGHT, REGION_BADGE_MAX_WIDTH, REGION_EDGE};
pub use self::task_preview::{PREVIEW_CLOSE, TaskPreview, TaskPreviewLayout};
use self::taskbar::Fades;
use super::text::clip_label;
use super::theme::{LockedTheme, ShellStyle};
use super::to_f32;
use crate::apps::{self, AppEntry};
use crate::damage::{DamageTracker, Rect};
use crate::ui::icons::AppIcon;
use crate::ui::motion::{FAST, NORMAL, RectTween, Tween, ease_out_cubic};
use crate::ui::tokens::{
    BarSpec, DOUBLE_CLICK, DOUBLE_CLICK_SLOP, TITLEBAR_BUTTON, TITLEBAR_BUTTON_INSET,
    TITLEBAR_HEIGHT, TITLEBAR_ICON_GAP, TITLEBAR_ICON_INSET,
};
use crate::ui::widgets::{
    Dwell, FLOAT_SHADOW_EXTENT, TOAST_MAX_WIDTH, TOOLTIP_MAX_WIDTH, toast_rect, tooltip_rect,
};

/// The taskbar's shape.
pub const BAR: BarSpec = BarSpec::CLARITY;
/// How far a window's drop shadow reaches past its frame.
pub const SHADOW_EXTENT: i32 = 36;

/// Resize handles reach this far outside a window's frame...
const RESIZE_OUTSIDE: i32 = 6;
/// The steps a touchpad's `delta` pixels scroll the shell by, one per
/// [`SCROLL_STEP`] pixels, with what falls short `carried` to the next; a
/// turn the other way starts afresh.
fn scroll_steps(carried: &mut i32, delta: i32) -> i32 {
    if delta == 0 {
        return 0;
    }
    if delta.signum() != carried.signum() {
        *carried = 0;
    }
    *carried = carried.saturating_add(delta);
    let steps = *carried / SCROLL_STEP;
    *carried -= steps * SCROLL_STEP;
    steps
}

/// How many pixels a touchpad scrolls the desktop's columns or the Start
/// menu's rows by one; a wheel steps by one a notch.
const SCROLL_STEP: i32 = 40;
/// The most steps one scroll takes, past which every list is at its end.
const MAX_SCROLL_STEPS: u32 = 64;
/// ...and this far inside it.
const RESIZE_INSIDE: i32 = 4;
/// Near a corner, this much of each edge resizes both ways.
const CORNER_GRAB: i32 = 16;
const MIN_WIDTH: i32 = 200;
const MIN_CLIENT_HEIGHT: i32 = 64;
const MIN_HEIGHT: i32 = TITLEBAR_HEIGHT + MIN_CLIENT_HEIGHT;
/// A window always keeps this much of its titlebar on the screen.
const KEEP_VISIBLE: i32 = 64;
/// Dragging the pointer this close to an edge of the work area snaps.
const SNAP_EDGE: i32 = 8;
/// A titlebar press becomes a drag after the pointer moves this far, and
/// a taskbar button press once it travels this far sideways.
const DRAG_THRESHOLD: i32 = 4;
const CASCADE_STEP: i32 = 32;
const CASCADE_SLOTS: i32 = 8;
const DEFAULT_WIDTH: i32 = 960;
const DEFAULT_HEIGHT: i32 = 640;
/// An app's button on the taskbar, of the bar's item height, and the icon
/// centered on it: every app's alike, pinned or not, running or not.
pub const TASK_BUTTON: i32 = 40;
pub const TASK_ICON: i32 = 24;
/// The clock's button, which opens the Control Center: its digits with
/// comfortable room either side.
const CLOCK_WIDTH: i32 = 64;
/// `Show desktop`'s strip at the bar's right end, and the gap before it.
pub const SHOW_DESKTOP_WIDTH: i32 = 10;
const SHOW_DESKTOP_GAP: i32 = 6;
/// `Alt+Tab` switcher tiles: their largest, kept in proportion as they
/// shrink to fit a narrow screen, and the padding.
const SWITCHER_TILE_WIDTH: i32 = 240;
const SWITCHER_TILE_HEIGHT: i32 = 188;
const SWITCHER_PADDING: i32 = 16;
/// A window tile's header, with its app icon and title over the preview,
/// and the room inside its edges: in the switcher and a taskbar button's
/// preview.
pub const TILE_HEADER: i32 = 32;
pub const TILE_PADDING: i32 = 8;
/// Keys whose press was forwarded to a window, so their release returns to
/// that same window and shell shortcuts never leak unpaired releases.
const MAX_FORWARDED_KEYS: usize = 32;
/// The Start menu: its widest, its gap to the screen's and taskbar's
/// edges, and its padding.
const MENU_WIDTH: i32 = 432;
const MENU_MARGIN: i32 = 8;
const MENU_INSET: i32 = 16;
/// Height of the Start menu's search box.
const MENU_SEARCH_HEIGHT: i32 = 38;
/// Where the section header's capitals are centered, and where the body
/// starts, from the card's top.
pub const MENU_HEADER_Y: i32 = 78;
const MENU_BODY_Y: i32 = 94;
/// The apps grid: its columns, a tile's height, room for its icon and a
/// name of up to two lines, the gaps between columns and rows, and how
/// many rows it shows, as the apps need.
const MENU_COLUMNS: usize = 4;
const TILE_HEIGHT: i32 = 92;
const TILE_COLUMN_GAP: i32 = 4;
const TILE_ROW_GAP: i32 = 4;
const MENU_MIN_ROWS: i32 = 2;
const MENU_MAX_ROWS: i32 = 3;
/// Height of one search result.
const RESULT_HEIGHT: i32 = 38;
/// The longest search, in characters.
const MAX_QUERY_CHARS: usize = 64;
/// How long the active app's mark takes to glide.
const MARK_GLIDE: Duration = Duration::from_millis(140);
/// How long a taskbar button takes to glide into its new place when a
/// dragged one passes it, the dragged one to settle when let go, and the
/// buttons to slide over when an app opens or closes.
const PILL_GLIDE: Duration = Duration::from_millis(140);
const PILL_SETTLE: Duration = Duration::from_millis(120);
const TASK_REFLOW: Duration = Duration::from_millis(160);
/// A window opening eases in over this long, from this scale and this
/// many pixels lower...
const WINDOW_OPEN: Duration = Duration::from_millis(150);
const OPEN_SCALE: f32 = 0.97;
const OPEN_DROP: f32 = 8.0;
/// ...and one minimizing eases out, or restored eases back in, over this
/// long, to or from this scale and this many pixels lower.
const WINDOW_MINIMIZE: Duration = Duration::from_millis(160);
const MINIMIZE_SCALE: f32 = 0.94;
const MINIMIZE_DROP: i32 = 24;
/// How a closed window shrinks about its center as it fades out.
const CLOSE_SCALE: f32 = 0.96;
/// An app button's mark: the active app's, a running one's.
const ACTIVE_MARK: f32 = 16.0;
const RESTING_MARK: f32 = 6.0;
/// How long a toast shows, its fade in and out ([`FAST`] each) included.
const TOAST_LIFE: Duration = Duration::from_millis(2500);
/// How far below its place a toast is as it starts to fade in, and as it
/// ends fading out: it rises in and sinks away.
pub const TOAST_RISE: i32 = 8;

/// A window's stable id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WindowId(u32);

impl WindowId {
    /// The id as a number.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// Where a window sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// Floating at its own position and size.
    Normal,
    /// Filling the work area.
    Maximized,
    /// The left half of the work area.
    SnappedLeft,
    /// The right half of the work area.
    SnappedRight,
    /// The whole screen, over the taskbar while it has the focus, with no
    /// frame, as its app asked.
    Fullscreen,
}

/// A titlebar button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleButton {
    /// Minimize to the taskbar.
    Minimize,
    /// Maximize, or restore when maximized or snapped.
    Maximize,
    /// Ask the app to close.
    Close,
}

/// What the pointer hovers, for highlights.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hover {
    /// A titlebar button.
    Button(WindowId, TitleButton),
    /// The taskbar button of an app not pinned, by its first window.
    Pill(WindowId),
    /// A pinned app's taskbar button, by its place among the pinned apps.
    Pinned(usize),
    /// The taskbar launcher.
    Launcher,
    /// The taskbar's clock.
    Clock,
    /// `Show desktop`'s strip at the taskbar's end.
    ShowDesktop,
    /// A desktop icon, by its place in the grid.
    DesktopIcon(usize),
}

impl Hover {
    /// The app button it is, if it is one.
    #[must_use]
    pub const fn task(self) -> Option<Task> {
        match self {
            Self::Pill(id) => Some(Task::Windows(id)),
            Self::Pinned(index) => Some(Task::Pinned(index)),
            _ => None,
        }
    }
}

/// An app's button on the taskbar: a pinned app's, by its place among the
/// pinned apps, whether or not its windows are open; or that of the open
/// windows of an app not pinned, by the first of them in the taskbar's
/// order. An app's windows stack under its one button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Task {
    /// A pinned app.
    Pinned(usize),
    /// An app not pinned, by its first window.
    Windows(WindowId),
}

impl Task {
    /// What the pointer over its button hovers.
    #[must_use]
    pub const fn hover(self) -> Hover {
        match self {
            Self::Pinned(index) => Hover::Pinned(index),
            Self::Windows(id) => Hover::Pill(id),
        }
    }
}

/// What the shell asks of the compositor after an input event. Events the
/// shell used itself (chrome, taskbar, shortcuts) produce nothing.
#[derive(Debug, Clone, PartialEq)]
pub enum ShellAction {
    /// Forward the pointer event to this window's app, at `x`, `y` in its
    /// client area.
    Pointer {
        /// The window.
        window: WindowId,
        /// From the client area's left edge.
        x: i32,
        /// From the client area's top edge.
        y: i32,
    },
    /// Forward the key event to this window's app.
    Key {
        /// The window.
        window: WindowId,
    },
    /// Ask this window's app to close.
    Close(WindowId),
    /// Start this app, chosen in the Start menu or by its shortcut on the
    /// desktop.
    LaunchApp(AppEntry),
    /// Open this folder, on the desktop or the desktop's own, in Files.
    OpenDesktopFolder(PathBuf),
    /// Open this file on the desktop with its default app.
    OpenDesktopFile(PathBuf),
    /// Show this file on the desktop in Quick Look.
    Preview(PathBuf),
    /// Show this file or folder on the desktop in the Quick Look already
    /// open, as the desktop's selection moved to it.
    FollowSelection(PathBuf),
    /// Open this file on the desktop with the app it names, chosen from
    /// the apps that open it.
    OpenDesktopFileWith {
        /// The file.
        path: PathBuf,
        /// The app's desktop file id.
        app_id: String,
    },
    /// Make the app it names, one of those that open this file on the
    /// desktop, the default for files of its type.
    SetDesktopFileDefault {
        /// The file.
        path: PathBuf,
        /// The app's desktop file id.
        app_id: String,
    },
    /// Make a new folder on the desktop.
    DesktopNewFolder,
    /// Make a new empty text file on the desktop.
    DesktopNewTextFile,
    /// Open a terminal in this folder, the desktop's or one on it.
    OpenTerminal(PathBuf),
    /// Show the Properties card of this desktop icon's file.
    DesktopProperties(String),
    /// Rename this desktop icon's file.
    DesktopRename {
        /// Its file name.
        from: String,
        /// The name it gets.
        to: String,
    },
    /// Delete these desktop icons' files and folders for good.
    DesktopDelete(Vec<String>),
    /// Move these desktop icons' files and folders to the Trash.
    DesktopTrash(Vec<String>),
    /// Move these desktop icons' files and folders into the desktop's
    /// folder of this name.
    DesktopMoveInto {
        /// Their file names.
        names: Vec<String>,
        /// The folder's file name.
        folder: String,
    },
    /// Put these desktop icons' files on the clipboard: `cut`, to move
    /// where they are pasted, or copied.
    DesktopCopy {
        /// Their file names.
        names: Vec<String>,
        cut: bool,
    },
    /// Paste the clipboard's files onto the desktop.
    DesktopPaste,
    /// Drop these desktop icons' files on what is at `x`, `y` on screen,
    /// as a drag from Files drops them.
    DesktopDropOnWindow {
        x: i32,
        y: i32,
        /// Their file names.
        names: Vec<String>,
    },
    /// Open the Trash in Files.
    OpenTrash,
    /// Delete everything in the Trash for good.
    EmptyTrash,
    /// List the desktop's folder again.
    DesktopRefresh,
    /// Put a shortcut to this app on the desktop, in the first free cell
    /// from `at`, or in the first free cell.
    AddToDesktop { app: AppEntry, at: Option<Cell> },
    /// Open Settings, where the desktop's look is chosen.
    OpenSettings,
    /// Open the Activity Monitor.
    OpenActivityMonitor,
    /// Read the memory and processor in use once, for the Control Center
    /// just opened to show ([`WindowManager::set_system_load`]).
    SampleSystemLoad,
    /// Move the taskbar to this edge, as choosing it in Settings does.
    SetTaskbarPosition(TaskbarPosition),
    /// Put this text on the clipboard.
    CopyText(String),
    /// Paste the clipboard's text into the desktop name being edited.
    PasteIntoRename,
    /// Switch the desktop to this scheme, as choosing it in Settings does.
    SetColorScheme(ColorScheme),
    /// Play the Seat's sound at this volume, from 0 to 100, or mute it.
    SetAudio { muted: bool, volume: u8 },
    /// Save a screenshot of this part of the screen, or of all of it, to
    /// the desktop and copy it.
    Screenshot(Option<Rect>),
}

/// One window.
#[derive(Debug)]
pub struct Window {
    id: WindowId,
    title: String,
    /// The app's id: xdg's app id, or X11's `WM_CLASS`; empty when unset.
    app_id: String,
    /// The icon its app gave it, which it shows over its app's.
    icon: Option<Arc<Pixmap>>,
    /// The frame as drawn now, titlebar included.
    rect: Rect,
    /// The floating frame to restore to.
    normal: Rect,
    placement: Placement,
    /// The placement it leaves full screen for.
    unfullscreen: Placement,
    minimized: bool,
    buffer: Option<Pixmap>,
    /// Whether `buffer` may show what is under it, as its app's buffer
    /// format says.
    alpha: Alpha,
    /// How shown it is, from 0 hidden to 1 shown: it eases in when the
    /// window opens or is restored, and out when it is minimized.
    shown: Tween,
    /// Whether it eases in as a new window does, more subtly than a
    /// restored one; until it is first minimized.
    opening: bool,
    /// Whether the shell draws its frame: titlebar, buttons and border.
    /// An app that draws its own frame fills the whole window.
    decorated: bool,
    /// Where it is stacked: among the windows, or floating over them.
    layer: Layer,
    /// Where its frame is drawn while it glides to `rect` after being
    /// maximized, restored or snapped; a pointer moving or resizing it
    /// settles it at once, so the frame follows the pointer exactly.
    bounds: Option<RectTween>,
    /// Client-declared minimum and maximum content sizes (`0` = unbounded).
    min_size: (i32, i32),
    max_size: (i32, i32),
    /// Whether this window has ever committed a client buffer; distinguishes
    /// freshly created windows from existing X11 windows whose surface was
    /// temporarily detached.
    draw_state: DrawState,
}

/// Whether a window's pixels may show what is under them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Alpha {
    /// Some may be translucent: they are blended over what is under them.
    Blended,
    /// Every pixel is opaque: drawn over, it hides what is under it.
    Opaque,
}

/// Whether a window has ever committed a client buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrawState {
    Unseen,
    Drawn,
}

/// Where a window is stacked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layer {
    /// Among the other windows.
    Window,
    /// The Quick Look panel: it floats over the windows, centered in the
    /// work area and frameless, with no taskbar button and no place in
    /// `Alt+Tab`. It stays until it is closed, or `Show desktop` closes
    /// it, while the windows under it may take the focus: it is `focused`
    /// as it opens or is pressed, and not once a window opened, pressed or
    /// switched to under it is.
    Panel { focused: bool },
}

/// How a window is drawn while it opens, minimizes or is restored: scaled
/// about its center, `dy` pixels lower, at `opacity`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowMotion {
    /// Its scale, at most 1.
    pub scale: f32,
    /// How far below its place it is.
    pub dy: f32,
    /// Its opacity, from 0 to 1.
    pub opacity: f32,
}

impl WindowMotion {
    /// Whether the window is at rest, drawn as it is.
    #[must_use]
    pub fn is_rest(self) -> bool {
        self.scale >= 1.0 && self.opacity >= 1.0
    }
}

impl Window {
    /// The window's id.
    #[must_use]
    pub const fn id(&self) -> WindowId {
        self.id
    }

    /// Its title.
    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Its app's id, empty when the app set none.
    #[must_use]
    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    /// Its frame on the screen, titlebar included.
    #[must_use]
    pub const fn rect(&self) -> Rect {
        self.rect
    }

    /// Where it sits.
    #[must_use]
    pub const fn placement(&self) -> Placement {
        self.placement
    }

    /// Whether it is minimized to the taskbar.
    #[must_use]
    pub const fn is_minimized(&self) -> bool {
        self.minimized
    }

    /// Whether the shell draws its frame; `false` when the app draws its
    /// own, or it is full screen.
    #[must_use]
    pub fn is_decorated(&self) -> bool {
        self.decorated && !self.is_panel() && self.placement != Placement::Fullscreen
    }

    /// Whether it is the Quick Look panel, floating over the windows.
    #[must_use]
    pub const fn is_panel(&self) -> bool {
        matches!(self.layer, Layer::Panel { .. })
    }

    /// How tall the shell's titlebar on it is: none when the app draws
    /// its own frame.
    fn titlebar_height(&self) -> i32 {
        if self.is_decorated() {
            TITLEBAR_HEIGHT
        } else {
            0
        }
    }

    /// The narrowest its frame may be.
    fn min_width(&self) -> i32 {
        self.min_size.0.max(MIN_WIDTH)
    }

    /// The shortest its frame may be: the titlebar and a usable client
    /// area.
    fn min_height(&self) -> i32 {
        self.titlebar_height()
            .saturating_add(self.min_size.1.max(MIN_CLIENT_HEIGHT))
    }

    /// The widest its frame may be, when the client bounded it.
    fn max_width(&self) -> Option<i32> {
        (self.max_size.0 > 0).then(|| self.max_size.0.max(self.min_width()))
    }

    /// The tallest its frame may be, when the client bounded it.
    fn max_height(&self) -> Option<i32> {
        (self.max_size.1 > 0).then(|| {
            self.titlebar_height()
                .saturating_add(self.max_size.1)
                .max(self.min_height())
        })
    }

    /// Whether `width` by `height` stays within the client's declared minimum
    /// and maximum bounds (with minimums capped to `work` so a window can
    /// still maximize on a smaller screen).
    fn allows_size(&self, width: i32, height: i32, work: Rect) -> bool {
        self.min_width().min(work.width()) <= width
            && self.min_height().min(work.height()) <= height
            && self.max_width().is_none_or(|max| width <= max)
            && self.max_height().is_none_or(|max| height <= max)
    }

    /// Whether the person may drag-resize this window on at least one axis.
    #[must_use]
    pub fn is_resizable(&self) -> bool {
        let fixed_w = self.max_width().is_some_and(|max| max <= self.min_width());
        let fixed_h = self
            .max_height()
            .is_some_and(|max| max <= self.min_height());
        !(fixed_w && fixed_h)
    }

    /// Whether the window can fill `work` without exceeding its declared
    /// maximum size.
    #[must_use]
    pub fn is_maximizable(&self, work: Rect) -> bool {
        self.allows_size(work.width(), work.height(), work)
    }

    /// Clamps `normal` to this window's size limits within `work`.
    fn clamp_normal(&self, normal: Rect, work: Rect, center: bool) -> Rect {
        let min_w = self.min_width().min(work.width());
        let max_w = self
            .max_width()
            .map_or(work.width(), |limit| limit.min(work.width()));
        let min_h = self.min_height().min(work.height());
        let max_h = self
            .max_height()
            .map_or(work.height(), |limit| limit.min(work.height()));
        let width = between(normal.width(), min_w, max_w);
        let height = between(normal.height(), min_h, max_h);
        let (x, y) = if center {
            (
                work.x() + (work.width() - width) / 2,
                work.y() + (work.height() - height) / 2,
            )
        } else {
            (
                between(
                    normal.x(),
                    work.x() - width + KEEP_VISIBLE,
                    work.right() - KEEP_VISIBLE,
                ),
                between(normal.y(), work.y(), work.bottom() - TITLEBAR_HEIGHT),
            )
        };
        Rect::new_clamped(x, y, width, height)
    }

    /// The app's last committed pixels, premultiplied RGBA at the screen's
    /// scale.
    #[must_use]
    pub const fn buffer(&self) -> Option<&Pixmap> {
        self.buffer.as_ref()
    }

    /// Whether every pixel of its app's [`buffer`](Self::buffer) is opaque,
    /// as its app's buffer format says.
    #[must_use]
    pub fn is_opaque(&self) -> bool {
        self.alpha == Alpha::Opaque
    }
}

/// An unframed surface above the windows: an X11 menu, dropdown or
/// tooltip, placed by its app. It takes the pointer but never the focus,
/// and has no taskbar pill.
#[derive(Debug)]
pub struct Overlay {
    id: WindowId,
    rect: Rect,
    buffer: Option<Pixmap>,
}

impl Overlay {
    /// The overlay's id, from the windows' ids.
    #[must_use]
    pub const fn id(&self) -> WindowId {
        self.id
    }

    /// Where it is on the screen.
    #[must_use]
    pub const fn rect(&self) -> Rect {
        self.rect
    }

    /// The app's last committed pixels, premultiplied RGBA at the screen's
    /// scale.
    #[must_use]
    pub const fn buffer(&self) -> Option<&Pixmap> {
        self.buffer.as_ref()
    }
}

/// The taskbar's parts on the screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskbarLayout {
    /// The whole bar.
    pub bar: Rect,
    /// The launcher button, at the left.
    pub launcher: Rect,
    /// The pinned apps' buttons after it, anchored in the pinned order,
    /// each by its place among the pinned apps, whether its windows are
    /// open or not.
    pub pinned: Vec<(usize, Rect)>,
    /// The buttons of the running apps not pinned after them, each by its
    /// first window, in the taskbar's order: the order they opened, as
    /// dragging buttons rearranged it.
    pub pills: Vec<(WindowId, Rect)>,
    /// The clock, when shown.
    pub clock: Option<Rect>,
    /// `Show desktop`'s strip, at the bar's very end.
    pub show_desktop: Rect,
}

impl TaskbarLayout {
    /// Every app button, pinned first, and where it is.
    pub fn tasks(&self) -> impl Iterator<Item = (Task, Rect)> + '_ {
        let pinned = self
            .pinned
            .iter()
            .map(|&(index, rect)| (Task::Pinned(index), rect));
        let pills = self
            .pills
            .iter()
            .map(|&(id, rect)| (Task::Windows(id), rect));
        pinned.chain(pills)
    }

    /// Where `task`'s button is, if shown.
    #[must_use]
    pub fn task(&self, task: Task) -> Option<Rect> {
        self.tasks()
            .find(|&(shown, _)| shown == task)
            .map(|(_, rect)| rect)
    }

    /// Where the room for the app buttons ends: at the tray.
    fn tray_left(&self) -> i32 {
        self.clock.map_or(self.show_desktop.x(), Rect::x)
    }
}

/// The open Start menu.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LauncherMenu {
    /// What was typed to search the apps.
    pub query: String,
    /// The highlighted app, an index into [`LauncherMenu::matches`]; Enter
    /// starts it. None until an arrow key picks one, or a search is
    /// typed, which picks the best match.
    pub selected: Option<usize>,
    /// The app under the pointer, an index into the matches too.
    pub hovered: Option<usize>,
    /// The first match listed, when there are more than fit: always at
    /// the start of a row.
    first: usize,
    /// The apps matching `query`, as indices into
    /// [`WindowManager::apps`], found again only when `query` or the apps
    /// change, never on a pointer move, a key that moves the highlight, or
    /// a redraw.
    matches: Vec<usize>,
}

impl LauncherMenu {
    /// The apps matching the search, in the menu's order, as indices into
    /// [`WindowManager::apps`].
    #[must_use]
    pub fn matches(&self) -> &[usize] {
        &self.matches
    }
}

/// An app's text the Start menu searches, in lower case, worked out once
/// when the apps are set.
#[derive(Debug)]
struct AppKey {
    name: String,
    comment: Option<String>,
}

impl AppKey {
    fn new(app: &AppEntry) -> Self {
        Self {
            name: app.name.to_lowercase(),
            comment: app.comment.as_deref().map(str::to_lowercase),
        }
    }

    /// How well the lower-case `query` matches, best first: the name
    /// starts with it, a word of the name does, the name holds it, or the
    /// description does. `None` when nothing holds it; everything matches
    /// an empty query alike.
    fn rank(&self, query: &str) -> Option<u8> {
        if query.is_empty() || self.name.starts_with(query) {
            Some(0)
        } else if self
            .name
            .split([' ', '-', '.', '_'])
            .any(|word| word.starts_with(query))
        {
            Some(1)
        } else if self.name.contains(query) {
            Some(2)
        } else if self
            .comment
            .as_ref()
            .is_some_and(|comment| comment.contains(query))
        {
            Some(3)
        } else {
            None
        }
    }
}

/// The Start menu's parts on the screen. With nothing typed, its body
/// shows the apps as a grid; while searching, as a list of results. The
/// card is as large either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LauncherMenuLayout {
    /// The whole card.
    pub card: Rect,
    /// The search box.
    pub search: Rect,
    /// Where the apps are, or why there are none.
    pub body: Rect,
    /// Whether the body is the apps grid rather than search results.
    pub grid: bool,
    /// The first match shown.
    first: usize,
    /// How many matches the body holds at once.
    capacity: usize,
    /// How many matches are shown.
    shown: usize,
}

impl LauncherMenuLayout {
    /// Each match shown: its index among the matches, and where.
    pub fn items(&self) -> impl Iterator<Item = (usize, Rect)> + use<> {
        let layout = *self;
        (self.first..self.first + self.shown)
            .zip(0..)
            .map(move |(index, slot)| (index, layout.slot(slot)))
    }

    /// Where the `index`th match is shown, if it is.
    #[must_use]
    pub fn item(&self, index: usize) -> Option<Rect> {
        let slot = index
            .checked_sub(self.first)
            .filter(|&slot| slot < self.shown)?;
        Some(self.slot(i32::try_from(slot).ok()?))
    }

    /// The match shown at `x`, `y`.
    #[must_use]
    pub fn item_at(&self, x: i32, y: i32) -> Option<usize> {
        self.items()
            .find(|(_, item)| item.contains(x, y))
            .map(|(index, _)| index)
    }

    /// How many matches a row holds: a grid row's tiles, or one result.
    const fn columns(&self) -> usize {
        if self.grid { MENU_COLUMNS } else { 1 }
    }

    /// How many rows the body shows at once.
    fn rows(&self) -> usize {
        (self.capacity / self.columns()).max(1)
    }

    /// The `slot`th place in the body: a tile of the grid, or a result.
    fn slot(&self, slot: i32) -> Rect {
        let body = self.body;
        if self.grid {
            let columns = i32::try_from(MENU_COLUMNS).unwrap_or(1);
            let width = (body.width() - (columns - 1) * TILE_COLUMN_GAP) / columns;
            let (column, row) = (slot % columns, slot / columns);
            Rect::new_clamped(
                body.x() + column * (width + TILE_COLUMN_GAP),
                body.y() + row * (TILE_HEIGHT + TILE_ROW_GAP),
                width,
                TILE_HEIGHT,
            )
        } else {
            Rect::new_clamped(
                body.x(),
                body.y() + slot * RESULT_HEIGHT,
                body.width(),
                RESULT_HEIGHT,
            )
        }
    }

    /// The furthest down the body scrolls for `matches` apps: the first
    /// match of the last screenful of rows.
    fn last_first(&self, matches: usize) -> usize {
        let columns = self.columns();
        matches
            .div_ceil(columns)
            .saturating_sub(self.rows())
            .saturating_mul(columns)
    }
}

/// The open `Alt+Tab` switcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Switcher {
    /// Windows, most recently used first.
    pub order: Vec<WindowId>,
    /// The index of the highlighted one.
    pub selected: usize,
}

/// The side edge a resize moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Horizontal {
    /// The left edge.
    Left,
    /// The right edge.
    Right,
}

/// The top or bottom edge a resize moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vertical {
    /// The top edge.
    Top,
    /// The bottom edge.
    Bottom,
}

/// The edges a resize moves: a side, the top or bottom, or a corner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResizeEdges {
    horizontal: Option<Horizontal>,
    vertical: Option<Vertical>,
}

impl ResizeEdges {
    /// The edges to move, or `None` when neither is given.
    #[must_use]
    pub const fn new(horizontal: Option<Horizontal>, vertical: Option<Vertical>) -> Option<Self> {
        if horizontal.is_none() && vertical.is_none() {
            return None;
        }
        Some(Self {
            horizontal,
            vertical,
        })
    }

    const fn cursor(self) -> &'static str {
        match (self.horizontal, self.vertical) {
            (Some(Horizontal::Left), Some(Vertical::Top))
            | (Some(Horizontal::Right), Some(Vertical::Bottom)) => "nwse-resize",
            (Some(Horizontal::Right), Some(Vertical::Top))
            | (Some(Horizontal::Left), Some(Vertical::Bottom)) => "nesw-resize",
            (Some(_), None) => "ew-resize",
            (None, Some(_)) => "ns-resize",
            (None, None) => DEFAULT_CURSOR,
        }
    }
}

const DEFAULT_CURSOR: &str = "default";
/// Over what a click acts on, over what is typed into, and while
/// something is dragged.
const POINTER_CURSOR: &str = "pointer";
const TEXT_CURSOR: &str = "text";
const GRABBING_CURSOR: &str = "grabbing";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Resize(ResizeEdges),
    Button(TitleButton),
    Titlebar,
    Client,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hit {
    ContextMenu,
    ControlCenter,
    Menu,
    Overlay(WindowId),
    /// The open switcher's card, and the window of its tile there.
    Switcher(Option<WindowId>),
    /// The open preview of a taskbar button's windows: the window of the
    /// thumbnail there, and whether its close button.
    TaskPreview(Option<(WindowId, bool)>),
    Launcher,
    Pill(WindowId),
    Pinned(usize),
    Clock,
    ShowDesktop,
    Taskbar,
    Window(WindowId, Part),
    DesktopIcon(usize),
    Desktop,
}

#[derive(Debug, Clone)]
enum Drag {
    Move {
        id: WindowId,
        /// The pointer's offset from the frame's top-left corner.
        grab: (i32, i32),
        start: (i32, i32),
        moved: bool,
    },
    Resize {
        id: WindowId,
        edges: ResizeEdges,
        from: Rect,
        start: (i32, i32),
    },
    /// A titlebar button is held down; it acts on release over it.
    Button(WindowId, TitleButton),
    /// A taskbar button is held down: released before it travels
    /// [`DRAG_THRESHOLD`] sideways it is a click; from there, a drag that
    /// moves it along the taskbar.
    Pill {
        id: WindowId,
        /// Where the pointer pressed it.
        start_x: i32,
        /// The pointer's offset from the button's left edge then.
        grab_x: i32,
        /// Where the pointer is.
        current_x: i32,
        dragging: bool,
    },
    /// A Start menu app is held down: it starts on release over it, and
    /// dragged past [`DRAG_THRESHOLD`] it is carried to the desktop.
    Tile { index: usize, start: (i32, i32) },
    /// A Start menu app carried to the desktop: dropped there, it gets a
    /// shortcut in the cell under the pointer.
    LauncherApp { app: AppEntry },
    /// The `index`th pinned app's icon is held down: it starts on release
    /// unmoved, and `dragging` past [`DRAG_THRESHOLD`] it is carried along
    /// the taskbar, to move there when dropped; dropped off it, it stays.
    PinnedApp {
        index: usize,
        app: AppEntry,
        start: (i32, i32),
        dragging: bool,
    },
    /// A press on the desktop around its icons: dragged past
    /// [`DRAG_THRESHOLD`], a marquee from `start` to `current` that selects
    /// the icons it touches besides those in `base`.
    Marquee {
        start: (i32, i32),
        current: Option<(i32, i32)>,
        base: HashSet<String>,
    },
    /// A press on a selected desktop icon, `pressed`: dragged past
    /// [`DRAG_THRESHOLD`], the selection is carried, with the pointer at
    /// `grab` in the pressed icon's tile; released unmoved with
    /// `collapse`, only the pressed icon stays selected.
    DesktopItems {
        start: (i32, i32),
        grab: (i32, i32),
        moved: bool,
        pressed: String,
        collapse: bool,
    },
    /// A press in a window's client area: the app keeps the pointer, and
    /// gets every other press and release, until all its buttons are up,
    /// wherever the pointer goes.
    Client {
        id: WindowId,
        /// The buttons held, as [`button_bit`]s.
        buttons: u8,
    },
    /// A part of the Control Center is held down; it acts on release over
    /// it.
    Control(ControlPart),
    /// The volume slider follows the pointer until it is let go.
    VolumeSlider,
}

impl Drag {
    const fn window(&self) -> Option<WindowId> {
        match *self {
            Self::Move { id, .. }
            | Self::Resize { id, .. }
            | Self::Button(id, _)
            | Self::Pill { id, .. }
            | Self::Client { id, .. } => Some(id),
            Self::Tile { .. }
            | Self::LauncherApp { .. }
            | Self::PinnedApp { .. }
            | Self::Marquee { .. }
            | Self::DesktopItems { .. }
            | Self::Control(_)
            | Self::VolumeSlider => None,
        }
    }
}

const fn button_bit(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Middle => 2,
        MouseButton::Right => 4,
    }
}

/// One modifier, held while either of its keys is.
#[derive(Debug, Clone, Copy, Default)]
struct Modifier {
    left: bool,
    right: bool,
}

impl Modifier {
    const fn held(self) -> bool {
        self.left || self.right
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Modifiers {
    alt: Modifier,
    ctrl: Modifier,
    shift: Modifier,
    logo: Modifier,
}

impl Modifiers {
    /// Records a press or release of `code`, if it is a modifier key.
    fn update(&mut self, code: &str, down: bool) {
        let key = match code {
            "AltLeft" => &mut self.alt.left,
            "AltRight" => &mut self.alt.right,
            "ControlLeft" => &mut self.ctrl.left,
            "ControlRight" => &mut self.ctrl.right,
            "ShiftLeft" => &mut self.shift.left,
            "ShiftRight" => &mut self.shift.right,
            "MetaLeft" | "OSLeft" => &mut self.logo.left,
            "MetaRight" | "OSRight" => &mut self.logo.right,
            _ => return,
        };
        *key = down;
    }
}

/// A taskbar button gliding from where it was drawn into its place:
/// `offset` eases to 0 over `duration` from the tick after it was set, and
/// until then it is drawn in place.
#[derive(Debug, Clone, Copy)]
struct TaskGlide {
    task: Task,
    offset: Tween,
    duration: Duration,
}

/// What a toast tells: that something is done, a note, or what failed;
/// its badge shows which.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    /// Something asked for is done.
    Done,
    /// A note.
    Note,
    /// Something asked for failed.
    Failed,
}

/// A short note at the foot of the screen, such as what failed: it fades in,
/// shows and fades out by itself, over [`TOAST_LIFE`] from `shown_at`.
#[derive(Debug, Clone)]
struct Toast {
    kind: ToastKind,
    text: String,
    shown_at: Instant,
}

impl Toast {
    /// How far into its life it is at `now`.
    fn age(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.shown_at)
    }

    /// How shown it is at `now`, from 0 to 1: eased in over [`FAST`], then
    /// shown, then eased out over [`FAST`] to end at [`TOAST_LIFE`]. Under
    /// `reduced_motion`, it shows at full opacity for [`TOAST_LIFE`] without
    /// fading.
    fn opacity(&self, now: Instant, reduced_motion: bool) -> f32 {
        let age = self.age(now);
        if reduced_motion {
            return if age < TOAST_LIFE { 1.0 } else { 0.0 };
        }
        let fade = FAST.as_secs_f32();
        let into = age.as_secs_f32() / fade;
        let left = TOAST_LIFE.saturating_sub(age).as_secs_f32() / fade;
        ease_out_cubic(into).min(1.0 - ease_out_cubic(1.0 - left))
    }

    /// Whether it fades in or out at `now`.
    fn is_fading(&self, now: Instant, reduced_motion: bool) -> bool {
        if reduced_motion {
            return false;
        }
        let age = self.age(now);
        age < FAST || (TOAST_LIFE.saturating_sub(FAST)..TOAST_LIFE).contains(&age)
    }

    /// When it next changes with no frame drawing it: when it starts to
    /// fade out, then when it is gone (or straight to gone under
    /// `reduced_motion`).
    fn deadline(&self, now: Instant, reduced_motion: bool) -> Instant {
        if reduced_motion {
            return self.shown_at + TOAST_LIFE;
        }
        let fade_out = self.shown_at + TOAST_LIFE.saturating_sub(FAST);
        if now < fade_out {
            fade_out
        } else {
            self.shown_at + TOAST_LIFE
        }
    }
}

/// The desktop's windows, taskbar and interaction state.
#[derive(Debug)]
pub struct WindowManager {
    width: i32,
    height: i32,
    theme: Theme,
    style: ShellStyle,
    locked: LockedTheme,
    mode: SeatMode,
    /// Bottom to top.
    windows: Vec<Window>,
    /// The windows in the taskbar's order: as they opened, then as
    /// dragging their buttons rearranged them.
    taskbar_order: Vec<WindowId>,
    /// Taskbar buttons gliding into their places.
    task_glides: Vec<TaskGlide>,
    /// The taskbar's parts' light under the pointer, and the app buttons'
    /// press, each easing in and out.
    task_glow: Fades<Hover>,
    task_press: Fades<Task>,
    /// The pinned app just started, its button hopping once.
    bounce: Option<(usize, Tween)>,
    /// The preview of a taskbar button's windows, and the button the
    /// pointer rests on whose preview is due to show, and when.
    task_preview: Popover<TaskPreview>,
    preview_due: Option<(Task, Instant)>,
    /// The memory and processor in use, read once as the Control Center
    /// opened.
    system_load: Option<SystemLoad>,
    /// Bottom to top, all above the windows and the taskbar.
    overlays: Vec<Overlay>,
    next_id: u32,
    damage: DamageTracker,
    /// What the Start menu and the switcher redrew of themselves: unlike
    /// [`Self::damage`], it leaves what is behind them, and so their
    /// frosted glass, as it was.
    popup_damage: DamageTracker,
    /// Counts the changes behind an open popup's card, whose frosted glass
    /// is then blurred again.
    backdrop_revision: u64,
    pointer: (i32, i32),
    /// The pixels a touchpad scrolled the shell short of a step, signed,
    /// across and down.
    scrolled: (i32, i32),
    drag: Option<Drag>,
    hover: Option<Hover>,
    cursor: &'static str,
    snap_preview: Option<Rect>,
    /// The snap preview drawn, kept while it fades out, and how shown it
    /// is, from 0 to 1.
    snap_drawn: Option<Rect>,
    snap_shown: Tween,
    switcher: Option<Switcher>,
    /// The switcher just dismissed, kept only while it fades out, and how
    /// shown the switcher is, from 0 to 1.
    closing_switcher: Option<Switcher>,
    switcher_shown: Tween,
    /// Windows just closed, fading out where they were, each with whether
    /// it had the focus.
    closing: Vec<(Window, bool)>,
    modifiers: Modifiers,
    /// Keys whose press was forwarded to an app, paired with the receiving window.
    forwarded_keys: Vec<(String, WindowId)>,
    last_click: Option<(Instant, (i32, i32), WindowId)>,
    clock: String,
    /// The full date, the clock's tooltip.
    date: String,
    /// The tooltip of what the pointer rests on, by what it hovers.
    tooltip: Dwell<Hover>,
    /// Where the tooltip was last drawn and what it said, so it is redrawn
    /// when either changes or it goes away.
    drawn_tooltip: Option<(Rect, String)>,
    /// The toast showing, if any: a new one takes its place.
    toast: Option<Toast>,
    /// What the Start menu offers.
    apps: Vec<AppEntry>,
    /// What the Start menu searches, one per app.
    app_keys: Vec<AppKey>,
    launcher_menu: Option<LauncherMenu>,
    /// The Start menu just closed and its parts, kept only while it fades
    /// out.
    closing_menu: Option<(LauncherMenu, LauncherMenuLayout)>,
    /// When animations are sampled: the last [`WindowManager::tick`].
    now: Instant,
    /// The Start menu, from 0 closed to 1 open in place.
    menu_rise: Rise,
    /// The active window's mark, from 0 on the window focused before to 1
    /// on the one focused now, as `(before, now)`.
    mark: Tween,
    mark_windows: (Option<WindowId>, Option<WindowId>),
    /// Whether the last tick drew a frame of an animation.
    animating: bool,
    /// The icons under the windows, and their menus.
    desktop: desktop::Desktop,
    /// The apps pinned to the taskbar, by their desktop file ids, in its
    /// order, and whether they changed since they were last saved.
    pinned_apps: Vec<String>,
    pins_changed: bool,
    /// Where a Start menu app carried over the taskbar would be pinned:
    /// its place among the pinned apps, and the mark showing it.
    pin_drop: Option<(usize, Rect)>,
    /// The windows `Show desktop` minimized, to show again.
    shown_desktop: Option<taskbar::ShownDesktop>,
    /// The clock's popover.
    control_center: Popover<ControlCenter>,
    /// The day it is, counted from 1 January 1970, in UTC.
    today: i64,
    /// Whether the Seat's sound is muted, its volume from 0 to 100, kept
    /// while muted, and the one unmuting at zero restores: the last above
    /// zero.
    muted: bool,
    volume: u8,
    restore_volume: u8,
    /// The region screenshot under way.
    region: Option<screenshot::RegionSelect>,
}

impl WindowManager {
    /// An empty desktop of `width` by `height` pixels. Everything starts
    /// damaged, so the first frame draws the whole screen.
    #[must_use]
    pub fn new(width: u16, height: u16, theme: Theme, mode: SeatMode) -> Self {
        let mut damage = DamageTracker::new(width, height);
        damage.add_all();
        Self {
            width: i32::from(width).max(1),
            height: i32::from(height).max(1),
            style: ShellStyle::resolve(&theme),
            locked: LockedTheme::from_host(&theme, theme.mode()),
            theme,
            mode,
            windows: Vec::new(),
            taskbar_order: Vec::new(),
            task_glides: Vec::new(),
            task_glow: Fades::default(),
            task_press: Fades::default(),
            bounce: None,
            task_preview: Popover::default(),
            preview_due: None,
            system_load: None,
            overlays: Vec::new(),
            next_id: 1,
            popup_damage: DamageTracker::new(width, height),
            backdrop_revision: 0,
            damage,
            pointer: (0, 0),
            scrolled: (0, 0),
            drag: None,
            hover: None,
            cursor: DEFAULT_CURSOR,
            snap_preview: None,
            snap_drawn: None,
            snap_shown: Tween::settled(0.0),
            switcher: None,
            closing_switcher: None,
            switcher_shown: Tween::settled(0.0),
            closing: Vec::new(),
            modifiers: Modifiers::default(),
            forwarded_keys: Vec::new(),
            last_click: None,
            clock: String::new(),
            date: String::new(),
            tooltip: Dwell::default(),
            drawn_tooltip: None,
            toast: None,
            apps: Vec::new(),
            app_keys: Vec::new(),
            launcher_menu: None,
            closing_menu: None,
            now: Instant::now(),
            menu_rise: Rise::default(),
            mark: Tween::settled(1.0),
            mark_windows: (None, None),
            animating: false,
            desktop: desktop::Desktop::default(),
            pinned_apps: Vec::new(),
            pins_changed: false,
            pin_drop: None,
            shown_desktop: None,
            control_center: Popover::default(),
            today: 0,
            muted: false,
            volume: crate::audio::MAX_VOLUME,
            restore_volume: audio::RESTORED_VOLUME,
            region: None,
        }
    }

    // ---- State the renderer reads -------------------------------------

    /// The screen's size.
    #[must_use]
    pub const fn size(&self) -> (i32, i32) {
        (self.width, self.height)
    }

    /// The active theme.
    #[must_use]
    pub const fn theme(&self) -> &Theme {
        &self.theme
    }

    /// The resolved style.
    #[must_use]
    pub const fn style(&self) -> &ShellStyle {
        &self.style
    }

    /// Who drives the Seat, for the taskbar's mode dot.
    #[must_use]
    pub const fn mode(&self) -> SeatMode {
        self.mode
    }

    /// Which settings the host locked for the active color scheme.
    #[must_use]
    pub const fn locked(&self) -> LockedTheme {
        self.locked
    }

    /// Updates which settings the host locked for the active color scheme.
    pub fn set_locked(&mut self, locked: LockedTheme) {
        if self.locked == locked {
            return;
        }
        let was = self.locked;
        self.locked = locked;
        if was.mode != locked.mode && self.control_center.is_open() {
            if locked.mode {
                if let Some(center) = self.control_center.get_mut() {
                    center.clear_hovered(ControlPart::Appearance);
                }
                if matches!(self.drag, Some(Drag::Control(ControlPart::Appearance))) {
                    self.drag = None;
                }
            }
            self.damage_control_center();
        }
        if locked.taskbar && !was.taskbar {
            self.close_taskbar_menu();
        }
    }

    /// Every window, bottom to top.
    #[must_use]
    pub fn windows(&self) -> &[Window] {
        &self.windows
    }

    /// A window by id.
    #[must_use]
    pub fn window(&self, id: WindowId) -> Option<&Window> {
        self.windows.iter().find(|window| window.id == id)
    }

    /// Every overlay, bottom to top.
    #[must_use]
    pub fn overlays(&self) -> &[Overlay] {
        &self.overlays
    }

    /// An overlay by id.
    #[must_use]
    pub fn overlay(&self, id: WindowId) -> Option<&Overlay> {
        self.overlays.iter().find(|overlay| overlay.id == id)
    }

    /// Where a window's or an overlay's app draws.
    #[must_use]
    pub fn client_area(&self, id: WindowId) -> Option<Rect> {
        self.window(id)
            .map(|window| self.client_rect(window))
            .or_else(|| self.overlay(id).map(Overlay::rect))
    }

    /// The windows on screen, bottom to top: all but the minimized ones,
    /// or only the focused one (and the topmost app under any Quick Look
    /// panel, plus the panel itself) in borderless chrome.
    pub fn visible_windows(&self) -> impl Iterator<Item = &Window> {
        let focused = self.focused();
        let borderless = self.is_borderless();
        let behind = borderless
            .then(|| {
                self.windows
                    .iter()
                    .rev()
                    .find(|window| !window.minimized && !window.is_panel())
                    .map(Window::id)
            })
            .flatten();
        self.windows.iter().filter(move |window| {
            !window.minimized
                && (!borderless
                    || Some(window.id) == focused
                    || Some(window.id) == behind
                    || window.is_panel())
        })
    }

    /// The windows to draw, bottom to top: the visible ones, then over
    /// them those still easing out as they minimize or close, which
    /// nothing else sees.
    pub fn drawn_windows(&self) -> impl Iterator<Item = &Window> {
        let borderless = self.is_borderless();
        let minimizing = self.windows.iter().filter(move |window| {
            window.minimized && !borderless && window.shown.toward(0.0, self.now) > 0.0
        });
        let closing = self.closing.iter().map(|(window, _)| window);
        self.visible_windows().chain(minimizing).chain(closing)
    }

    /// Whether `window` is drawn as the focused one: it has the focus, or
    /// had it when it closed.
    #[must_use]
    pub fn is_drawn_focused(&self, window: &Window) -> bool {
        self.closed(window)
            .unwrap_or_else(|| self.focused() == Some(window.id))
    }

    /// Whether `window` is closed, fading out where it was, and if so
    /// whether it had the focus.
    fn closed(&self, window: &Window) -> Option<bool> {
        self.closing
            .iter()
            .find(|(closed, _)| closed.id == window.id)
            .map(|&(_, focused)| focused)
    }

    /// Where `window`'s frame is drawn now: gliding to its place after a
    /// maximize, restore or snap, else in it. A glide no tick has started
    /// yet shows its end, so what is drawn without a clock is settled.
    #[must_use]
    pub fn frame_rect(&self, window: &Window) -> Rect {
        match window.bounds {
            Some(bounds) if bounds.target() == window.rect => bounds.current(self.now),
            _ => window.rect,
        }
    }

    /// How `window` is drawn now: at rest, or on its way in or out.
    #[must_use]
    pub fn window_motion(&self, window: &Window) -> WindowMotion {
        let closing = self.closed(window).is_some();
        let target = if window.minimized || closing {
            0.0
        } else {
            1.0
        };
        let shown = window.shown.toward(target, self.now);
        let (scale, drop) = if closing {
            (CLOSE_SCALE, 0.0)
        } else if window.opening {
            (OPEN_SCALE, OPEN_DROP)
        } else {
            (MINIMIZE_SCALE, to_f32(MINIMIZE_DROP))
        };
        WindowMotion {
            scale: scale + (1.0 - scale) * shown,
            dy: drop * (1.0 - shown),
            opacity: shown,
        }
    }

    /// The window with keyboard focus: the topmost one not minimized,
    /// passing the Quick Look panel by while it doesn't have the focus,
    /// unless the desktop took the keyboard.
    #[must_use]
    pub fn focused(&self) -> Option<WindowId> {
        if self.desktop.focused && !self.is_borderless() {
            return None;
        }
        let mut shown = self.windows.iter().rev().filter(|window| !window.minimized);
        let top = shown.next()?;
        let focused = if top.layer == (Layer::Panel { focused: false }) {
            shown.find(|window| !window.is_panel()).unwrap_or(top)
        } else {
            top
        };
        Some(focused.id)
    }

    /// Whether the desktop is one full-bleed app with no chrome.
    #[must_use]
    pub fn is_borderless(&self) -> bool {
        self.style.chrome == WindowChrome::Borderless
    }

    /// What the pointer hovers.
    #[must_use]
    pub const fn hover(&self) -> Option<Hover> {
        self.hover
    }

    /// The titlebar button held down, if any.
    #[must_use]
    pub const fn pressed(&self) -> Option<(WindowId, TitleButton)> {
        match self.drag {
            Some(Drag::Button(id, button)) => Some((id, button)),
            _ => None,
        }
    }

    /// The taskbar button held down and not yet dragged, while the
    /// pointer is on it: slid off, it no longer looks pressed.
    #[must_use]
    pub fn pressed_pill(&self) -> Option<WindowId> {
        let Some(Drag::Pill {
            id,
            dragging: false,
            ..
        }) = self.drag
        else {
            return None;
        };
        let (x, y) = self.pointer;
        (self.hit_test(x, y) == Hit::Pill(id)).then_some(id)
    }

    /// The Start menu app held down, by its index among the matches, while
    /// the pointer is on it: slid off, it no longer looks pressed.
    #[must_use]
    pub fn pressed_tile(&self) -> Option<usize> {
        let Some(Drag::Tile { index, .. }) = self.drag else {
            return None;
        };
        let (x, y) = self.pointer;
        (self.launcher_menu_layout()?.item_at(x, y) == Some(index)).then_some(index)
    }

    /// The CSS cursor the viewer should show.
    #[must_use]
    pub const fn cursor(&self) -> &'static str {
        self.cursor
    }

    /// Where a dragged window will land if released now.
    #[must_use]
    pub const fn snap_preview(&self) -> Option<Rect> {
        self.snap_preview
    }

    /// The snap preview to draw and its opacity: shown while a dragged
    /// window would snap, fading in and out.
    #[must_use]
    pub fn drawn_snap_preview(&self) -> Option<(Rect, f32)> {
        let target = if self.snap_preview.is_some() {
            1.0
        } else {
            0.0
        };
        let opacity = self.snap_shown.toward(target, self.now);
        self.snap_drawn
            .filter(|_| opacity > 0.0)
            .map(|rect| (rect, opacity))
    }

    /// The open `Alt+Tab` switcher.
    #[must_use]
    pub const fn switcher(&self) -> Option<&Switcher> {
        self.switcher.as_ref()
    }

    /// The switcher to draw: the open one, or the one just dismissed while
    /// it fades out.
    #[must_use]
    pub const fn drawn_switcher(&self) -> Option<&Switcher> {
        match &self.switcher {
            Some(switcher) => Some(switcher),
            None => self.closing_switcher.as_ref(),
        }
    }

    /// How shown the switcher is, from 0 to 1, as it fades in or out.
    #[must_use]
    pub fn switcher_opacity(&self) -> f32 {
        let target = if self.switcher.is_some() { 1.0 } else { 0.0 };
        self.switcher_shown.toward(target, self.now)
    }

    /// The clock's text.
    #[must_use]
    pub fn clock(&self) -> &str {
        &self.clock
    }

    /// The tooltip showing: what it says, and the rect of what it
    /// describes, which it is placed by.
    #[must_use]
    pub fn tooltip(&self) -> Option<(&str, Rect)> {
        let hover = self.tooltip.shown()?;
        Some((self.tooltip_text(hover)?, self.hover_rect(hover)?))
    }

    /// Where the tooltip showing may draw, however long its text, its
    /// shadow included.
    #[must_use]
    pub fn tooltip_area(&self) -> Option<Rect> {
        let (_, anchor) = self.tooltip()?;
        let screen = Rect::new_clamped(0, 0, self.width, self.height);
        Some(tooltip_rect(anchor, TOOLTIP_MAX_WIDTH, screen).outset(FLOAT_SHADOW_EXTENT))
    }

    /// What the toast showing says, from when it is shown until it is
    /// gone, faded in or not.
    #[must_use]
    pub fn toast(&self) -> Option<&str> {
        self.toast.as_ref().map(|toast| toast.text.as_str())
    }

    /// The toast to draw, and how shown it is, from 0 to 1, as it fades in
    /// and out.
    #[must_use]
    pub fn drawn_toast(&self) -> Option<(ToastKind, &str, f32)> {
        let toast = self.toast.as_ref()?;
        let opacity = toast.opacity(self.now, self.style.reduced_motion);
        (opacity > 0.0).then_some((toast.kind, toast.text.as_str(), opacity))
    }

    /// Where the toast showing may draw, however long its text, its shadow
    /// and the room it rises through included: at the foot of the work
    /// area, so above a taskbar along the screen's foot.
    #[must_use]
    pub fn toast_area(&self) -> Option<Rect> {
        self.toast.as_ref()?;
        let area = toast_rect(TOAST_MAX_WIDTH, self.work_area()).outset(SHADOW_EXTENT);
        Some(Rect::new_clamped(
            area.x(),
            area.y(),
            area.width(),
            area.height() + TOAST_RISE,
        ))
    }

    /// When something changes by itself with no frame drawing it: a
    /// tooltip due to show, or a toast due to fade out or go. `None` while
    /// nothing waits, so an idle desktop sleeps.
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        let toast = self
            .toast
            .as_ref()
            .map(|toast| toast.deadline(self.now, self.style.reduced_motion));
        self.tooltip
            .deadline()
            .into_iter()
            .chain(toast)
            .chain(self.preview_deadline())
            .min()
    }

    /// The apps the Start menu offers.
    #[must_use]
    pub fn apps(&self) -> &[AppEntry] {
        &self.apps
    }

    /// The open Start menu.
    #[must_use]
    pub const fn launcher_menu(&self) -> Option<&LauncherMenu> {
        self.launcher_menu.as_ref()
    }

    /// The Start menu to draw and its parts: the open one, or the one
    /// just closed while it fades out.
    #[must_use]
    pub fn drawn_launcher_menu(&self) -> Option<(&LauncherMenu, LauncherMenuLayout)> {
        match &self.launcher_menu {
            Some(menu) => Some((menu, self.launcher_menu_layout()?)),
            None => self
                .closing_menu
                .as_ref()
                .map(|(menu, layout)| (menu, *layout)),
        }
    }

    /// How far the Start menu has risen into place, from 0 closed, just
    /// opened or faded out, to 1 in place.
    #[must_use]
    pub fn menu_rise(&self) -> f32 {
        self.menu_rise.value(self.launcher_menu.is_some(), self.now)
    }

    /// Whether the shell's popovers rise from above, off a taskbar at the
    /// screen's top, rather than from below.
    #[must_use]
    pub fn popovers_from_above(&self) -> bool {
        self.style.taskbar == TaskbarPosition::Top
    }

    /// Whether an animation is running, so frames should keep coming.
    #[must_use]
    pub fn has_active_animations(&self) -> bool {
        self.animating
            || self
                .toast
                .as_ref()
                .is_some_and(|toast| toast.is_fading(self.now, self.style.reduced_motion))
    }

    /// Moves animations on to `now`, before a frame is drawn: those that
    /// something changed since the last tick set off from here, and while
    /// any runs, and for the frame it ends on, what they move is redrawn.
    /// Returns whether one still runs.
    pub fn tick(&mut self, now: Instant) -> bool {
        let before = std::mem::replace(&mut self.now, now);
        let reduced = self.style.reduced_motion;
        let (menu_rising, menu_rose) =
            self.menu_rise
                .tick(self.launcher_menu.is_some(), now, before, reduced);
        let popovers = self.tick_popovers(now, before);
        let preview = self.tick_task_preview(now, before);
        let focused = self.focused();
        let mut mark_changed = false;
        if focused != self.mark_windows.1 {
            self.mark_windows = (self.mark_windows.1, focused);
            if reduced {
                self.mark = Tween::settled(1.0);
                mark_changed = true;
            } else {
                self.mark = Tween::settled(0.0);
                self.mark.animate_to(1.0, now, MARK_GLIDE);
            }
        } else if reduced && self.mark.is_active(before) {
            self.mark.finish();
            mark_changed = true;
        }
        let (taskbar, taskbar_moved) = self.tick_taskbar(now, before);
        let (under_bar, under_menu) = self.tick_windows(now, before);
        let desktop = self.tick_desktop(now, before);
        self.tooltip.wake(now);
        let toast = self.tick_toast(now, before);
        self.tick_snap_preview(now, before);
        let shown = if self.switcher.is_some() { 1.0 } else { 0.0 };
        let switcher_changed = if reduced {
            let moved = (self.switcher_shown.value(before) - shown).abs() >= f32::EPSILON;
            self.switcher_shown = Tween::settled(shown);
            moved
        } else {
            self.switcher_shown.retarget(shown, now, FAST);
            self.switcher_shown.is_active(now) || self.switcher_shown.is_active(before)
        };
        if switcher_changed {
            self.damage_switcher();
        }
        if self.switcher.is_none() && !self.switcher_shown.is_active(now) {
            self.closing_switcher = None;
        }
        let active = self.mark.is_active(now)
            || menu_rising
            || popovers
            || preview
            || taskbar
            || self.snap_shown.is_active(now)
            || self.switcher_shown.is_active(now)
            || !self.closing.is_empty()
            || self.windows.iter().any(|window| {
                window.shown.is_active(now) || window.bounds.is_some_and(|b| b.is_active(now))
            })
            || desktop;
        // The taskbar and the Start menu redraw for their own motion, and
        // on the frame it ends, and where a window moves under them.
        if taskbar
            || taskbar_moved
            || under_bar
            || mark_changed
            || self.mark.is_active(now)
            || self.mark.is_active(before)
        {
            self.damage_taskbar();
        }
        if menu_rising || menu_rose || under_menu {
            self.damage_menu_card();
        }
        if self.launcher_menu.is_none() && !menu_rising {
            self.closing_menu = None;
        }
        self.animating = active;
        // The toast redraws only itself as it fades.
        active || toast
    }

    /// Moves windows' open/minimize/close/bounds tweens on to `now` from
    /// `before` and damages each moved area; returns whether any moved area
    /// overlapped the taskbar or Start menu.
    fn tick_windows(&mut self, now: Instant, before: Instant) -> (bool, bool) {
        let reduced = self.style.reduced_motion;
        let mut moving = Vec::new();
        for window in &mut self.windows {
            let (shown, duration) = match (window.minimized, window.opening) {
                (true, _) => (0.0, WINDOW_MINIMIZE),
                (false, true) => (1.0, WINDOW_OPEN),
                (false, false) => (1.0, WINDOW_MINIMIZE),
            };
            if reduced {
                if (window.shown.value(before) - shown).abs() >= f32::EPSILON {
                    moving.push(window.rect);
                }
                window.shown = Tween::settled(shown);
                if let Some(bounds) = window.bounds.take() {
                    moving.push(bounds.extent().union(window.rect));
                }
            } else {
                window.shown.retarget(shown, now, duration);
                if window.shown.is_active(now) || window.shown.is_active(before) {
                    moving.push(window.rect);
                }
                if let Some(bounds) = &mut window.bounds {
                    if bounds.target() != window.rect {
                        bounds.retarget(window.rect, now, NORMAL);
                    }
                    moving.push(bounds.extent());
                    if !bounds.is_active(now) {
                        window.bounds = None;
                    }
                }
            }
        }
        if reduced {
            for (window, _) in self.closing.drain(..) {
                moving.push(window.rect);
            }
        } else {
            for (window, _) in &mut self.closing {
                window.shown.retarget(0.0, now, FAST);
                moving.push(window.rect);
            }
            self.closing
                .retain(|(window, _)| window.shown.is_active(now));
        }
        // A damage edge across the taskbar's or the Start menu's rounded
        // corners would draw them a shade off: one reached is redrawn whole.
        let (bar, menu) = if moving.is_empty() {
            (None, None)
        } else {
            let menu = self.drawn_launcher_menu().map(|(_, layout)| layout.card);
            (self.taskbar_bar(), menu)
        };
        let (mut under_bar, mut under_menu) = (false, false);
        for rect in moving {
            let area = rect.outset(SHADOW_EXTENT);
            let area = Rect::new_clamped(
                area.x(),
                area.y(),
                area.width(),
                area.height() + MINIMIZE_DROP,
            );
            self.damage.add(area);
            under_bar |= bar.is_some_and(|bar| area.intersect(bar).is_some());
            under_menu |= menu.is_some_and(|card| area.intersect(card).is_some());
        }
        (under_bar, under_menu)
    }

    /// Ends every animation where it is heading, as a screenshot shows the
    /// desktop: settled. All of it is redrawn.
    pub fn finish_animations(&mut self) {
        self.menu_rise.finish(self.launcher_menu.is_some());
        self.control_center.finish();
        self.task_preview.finish();
        self.mark.finish();
        self.snap_shown.finish();
        self.switcher_shown.finish();
        self.finish_taskbar();
        self.closing.clear();
        for window in &mut self.windows {
            window.shown.finish();
            window.bounds = None;
        }
        if self.launcher_menu.is_none() {
            self.closing_menu = None;
        }
        if self.snap_preview.is_none() {
            self.snap_drawn = None;
        }
        if self.switcher.is_none() {
            self.closing_switcher = None;
        }
        self.finish_desktop_animations();
        if let Some(toast) = &mut self.toast {
            let age = toast.age(self.now);
            if self.style.reduced_motion {
                if age >= TOAST_LIFE {
                    self.toast = None;
                }
            } else if age >= TOAST_LIFE.saturating_sub(FAST) {
                self.toast = None;
            } else if age < FAST {
                toast.shown_at = self.now.checked_sub(FAST).unwrap_or(toast.shown_at);
            }
        }
        self.animating = false;
        self.damage.add_all();
    }

    /// Moves the Control Center's rise or fade on to `now` from the tick
    /// `before`, redrawing it while it moves and on the frame it ends,
    /// where it was drawn; whether it still moves.
    fn tick_popovers(&mut self, now: Instant, before: Instant) -> bool {
        let center = self
            .control_center
            .drawn()
            .map(|_| self.control_center_card().card);
        let (moving, moved) = self
            .control_center
            .tick(now, before, self.style.reduced_motion);
        if let Some(card) = center.filter(|_| moving || moved) {
            self.damage_card(card);
        }
        moving
    }

    /// Moves the snap preview's fade on to `now` from the tick `before`,
    /// redrawing it while it runs and on the frame it ends, and lets go of
    /// the preview once it faded out.
    fn tick_snap_preview(&mut self, now: Instant, before: Instant) {
        let shown = if self.snap_preview.is_some() {
            1.0
        } else {
            0.0
        };
        let changed = if self.style.reduced_motion {
            let moved = (self.snap_shown.value(before) - shown).abs() >= f32::EPSILON;
            self.snap_shown = Tween::settled(shown);
            moved
        } else {
            self.snap_shown.retarget(shown, now, FAST);
            self.snap_shown.is_active(now) || self.snap_shown.is_active(before)
        };
        if changed && let Some(drawn) = self.snap_drawn {
            self.damage.add(drawn);
        }
        if self.snap_preview.is_none() && !self.snap_shown.is_active(now) {
            self.snap_drawn = None;
        }
    }

    /// Moves the toast on to `now` from the tick `before`: redrawn while it
    /// fades and on the frame a fade ends, and let go once its life is
    /// over. Returns whether it fades.
    fn tick_toast(&mut self, now: Instant, before: Instant) -> bool {
        let Some(toast) = &self.toast else {
            return false;
        };
        let reduced = self.style.reduced_motion;
        let over = toast.age(now) >= TOAST_LIFE;
        let fading = !over && toast.is_fading(now, reduced);
        if (fading || over || toast.is_fading(before, reduced))
            && let Some(area) = self.toast_area()
        {
            self.damage.add(area);
        }
        if over {
            self.toast = None;
        }
        fading
    }

    /// A window's icon: the one its app gave it, else that of its Start
    /// menu app, or else one from its app id and title.
    #[must_use]
    pub fn window_icon(&self, window: &Window) -> AppIcon {
        if let Some(icon) = &window.icon {
            return AppIcon::Image(Arc::clone(icon));
        }
        self.window_app(window).map_or_else(
            || AppIcon::for_window(&window.app_id, &window.title),
            AppIcon::for_app,
        )
    }

    /// Whether `app_id` already resolves to a built-in Hotseat icon or an
    /// installed Start menu app that has its own icon image.
    #[must_use]
    pub fn has_app_icon_for_id(&self, app_id: &str) -> bool {
        AppIcon::is_hotseat(app_id)
            || self
                .app_for_id(app_id)
                .is_some_and(|app| app.icon.is_some())
    }

    /// A window's Start menu app, the one its app id names
    /// ([`apps::app_for_window`]), or the browser when it names the
    /// browser's program.
    fn window_app(&self, window: &Window) -> Option<&AppEntry> {
        self.app_for_id(window.app_id.as_str())
    }

    /// The Start menu app matching `id`, or the browser when `id` names its
    /// program.
    fn app_for_id(&self, id: &str) -> Option<&AppEntry> {
        if id.is_empty() {
            return None;
        }
        let program = std::ffi::OsString::from(id.to_ascii_lowercase());
        apps::app_for_window(&self.apps, id).or_else(|| {
            self.apps
                .iter()
                .find(|app| app.is_browser && apps::is_browser(&program, &app.program))
        })
    }

    /// The apps matching the Start menu's search, in the menu's order:
    /// those whose name or description holds it, ignoring case, the best
    /// matches first. All of them while the menu is closed or nothing is
    /// typed.
    pub fn launcher_matches(&self) -> impl Iterator<Item = &AppEntry> {
        let menu = self.launcher_menu.as_ref();
        let all = menu.is_none().then(|| self.apps.iter());
        let found = menu.map(|menu| menu.matches.iter().filter_map(|&app| self.apps.get(app)));
        all.into_iter().flatten().chain(found.into_iter().flatten())
    }

    /// The `index`th match of the open Start menu's search.
    fn launcher_match(&self, index: usize) -> Option<&AppEntry> {
        let app = *self.launcher_menu.as_ref()?.matches.get(index)?;
        self.apps.get(app)
    }

    /// The screen minus the taskbar.
    #[must_use]
    pub fn work_area(&self) -> Rect {
        let full = Rect::new_clamped(0, 0, self.width, self.height);
        if self.is_borderless() {
            return full;
        }
        let taken = BAR.height + BAR.margin;
        match self.style.taskbar {
            TaskbarPosition::Hidden => full,
            TaskbarPosition::Bottom => Rect::new_clamped(0, 0, self.width, self.height - taken),
            TaskbarPosition::Top => Rect::new_clamped(0, taken, self.width, self.height - taken),
        }
    }

    /// The area a window's app draws in.
    #[must_use]
    pub fn client_rect(&self, window: &Window) -> Rect {
        self.client_in(window, window.rect)
    }

    /// The area a window's app is drawn in now, inside
    /// [`Self::frame_rect`].
    #[must_use]
    pub fn drawn_client_rect(&self, window: &Window) -> Rect {
        self.client_in(window, self.frame_rect(window))
    }

    /// The area a window's app draws in when its frame is `rect`.
    fn client_in(&self, window: &Window, rect: Rect) -> Rect {
        if self.is_borderless() {
            return rect;
        }
        let titlebar = window.titlebar_height();
        Rect::new_clamped(
            rect.x(),
            rect.y() + titlebar,
            rect.width(),
            rect.height() - titlebar,
        )
    }

    /// The titlebar buttons of `window` framed at `frame`: omits Maximize for
    /// bounded dialogs that cannot fill the work area, or returns empty when
    /// the theme hides window controls or the chrome is borderless.
    #[must_use]
    pub fn window_title_buttons(&self, window: &Window, frame: Rect) -> Vec<(TitleButton, Rect)> {
        if self.is_borderless() {
            return Vec::new();
        }
        let maximizable = window.is_maximizable(self.work_area());
        let button = |index: i32, from_right: bool| {
            let x = if from_right {
                frame.right() - TITLEBAR_BUTTON_INSET - (index + 1) * TITLEBAR_BUTTON
            } else {
                frame.x() + TITLEBAR_BUTTON_INSET + index * TITLEBAR_BUTTON
            };
            let y = frame.y() + TITLEBAR_BUTTON_INSET;
            Rect::new_clamped(x, y, TITLEBAR_BUTTON, TITLEBAR_BUTTON)
        };
        match (self.style.window_controls, maximizable) {
            (WindowControlsPosition::Hidden, _) => Vec::new(),
            (WindowControlsPosition::Right, true) => vec![
                (TitleButton::Minimize, button(2, true)),
                (TitleButton::Maximize, button(1, true)),
                (TitleButton::Close, button(0, true)),
            ],
            (WindowControlsPosition::Right, false) => vec![
                (TitleButton::Minimize, button(1, true)),
                (TitleButton::Close, button(0, true)),
            ],
            (WindowControlsPosition::Left, true) => vec![
                (TitleButton::Close, button(0, false)),
                (TitleButton::Minimize, button(1, false)),
                (TitleButton::Maximize, button(2, false)),
            ],
            (WindowControlsPosition::Left, false) => vec![
                (TitleButton::Close, button(0, false)),
                (TitleButton::Minimize, button(1, false)),
            ],
        }
    }

    /// The titlebar buttons of a window framed at `frame`, or `None` when
    /// the theme hides them or the chrome is borderless.
    #[must_use]
    pub fn title_buttons(&self, frame: Rect) -> Option<[(TitleButton, Rect); 3]> {
        if self.is_borderless() {
            return None;
        }
        let button = |index: i32, from_right: bool| {
            let x = if from_right {
                frame.right() - TITLEBAR_BUTTON_INSET - (index + 1) * TITLEBAR_BUTTON
            } else {
                frame.x() + TITLEBAR_BUTTON_INSET + index * TITLEBAR_BUTTON
            };
            let y = frame.y() + TITLEBAR_BUTTON_INSET;
            Rect::new_clamped(x, y, TITLEBAR_BUTTON, TITLEBAR_BUTTON)
        };
        match self.style.window_controls {
            WindowControlsPosition::Hidden => None,
            WindowControlsPosition::Right => Some([
                (TitleButton::Minimize, button(2, true)),
                (TitleButton::Maximize, button(1, true)),
                (TitleButton::Close, button(0, true)),
            ]),
            WindowControlsPosition::Left => Some([
                (TitleButton::Close, button(0, false)),
                (TitleButton::Minimize, button(1, false)),
                (TitleButton::Maximize, button(2, false)),
            ]),
        }
    }

    /// Where a window's app icon and title go, clear of the buttons: from
    /// the icon's inset, or, with the buttons on the left, as wide on both
    /// sides so they center in the frame.
    #[must_use]
    pub fn title_area(&self, frame: Rect) -> Rect {
        let buttons = TITLEBAR_BUTTON_INSET + 3 * TITLEBAR_BUTTON + TITLEBAR_ICON_GAP;
        let (left, right) = match self.style.window_controls {
            WindowControlsPosition::Right => (TITLEBAR_ICON_INSET, buttons),
            WindowControlsPosition::Left => (buttons, buttons),
            WindowControlsPosition::Hidden => (TITLEBAR_ICON_INSET, TITLEBAR_ICON_INSET),
        };
        Rect::new_clamped(
            frame.x() + left,
            frame.y(),
            frame.width() - left - right,
            TITLEBAR_HEIGHT,
        )
    }

    /// The taskbar, or `None` when it is hidden.
    #[must_use]
    pub fn taskbar_bar(&self) -> Option<Rect> {
        let y = match self.style.taskbar {
            _ if self.is_borderless() => return None,
            TaskbarPosition::Hidden => return None,
            TaskbarPosition::Bottom => self.height - BAR.height - BAR.margin,
            TaskbarPosition::Top => BAR.margin,
        };
        Some(Rect::new_clamped(
            BAR.margin,
            y,
            self.width - 2 * BAR.margin,
            BAR.height,
        ))
    }

    /// The taskbar's launcher button, or `None` when the taskbar is hidden.
    fn launcher_rect(&self) -> Option<Rect> {
        self.taskbar_layout().map(|layout| layout.launcher)
    }

    /// The open Start menu's parts, or `None` when it is closed: a card at
    /// the screen's left, just off the taskbar, as large whatever is
    /// typed. Hit testing and drawing both use it.
    #[must_use]
    pub fn launcher_menu_layout(&self) -> Option<LauncherMenuLayout> {
        let menu = self.launcher_menu.as_ref()?;
        let bar = self.taskbar_bar()?;
        let rows = self.menu_rows();
        let body_height = rows * TILE_HEIGHT + (rows - 1) * TILE_ROW_GAP;
        let width = MENU_WIDTH.min(self.width - 2 * MENU_MARGIN);
        let height = MENU_BODY_Y + body_height + MENU_INSET;
        // On a screen too short for it, it keeps its top on the screen.
        let y = if bar.y() == 0 {
            bar.bottom() + MENU_MARGIN
        } else {
            (bar.y() - MENU_MARGIN - height).max(0)
        };
        let card = Rect::new_clamped(MENU_MARGIN, y, width, height);
        let inner = card.width() - 2 * MENU_INSET;
        let search = Rect::new_clamped(
            card.x() + MENU_INSET,
            card.y() + MENU_INSET,
            inner,
            MENU_SEARCH_HEIGHT,
        );
        let body = Rect::new_clamped(
            card.x() + MENU_INSET,
            card.y() + MENU_BODY_Y,
            inner,
            body_height,
        );
        let grid = menu.query.is_empty();
        let capacity = if grid {
            usize::try_from(rows).unwrap_or(1) * MENU_COLUMNS
        } else {
            usize::try_from(body_height / RESULT_HEIGHT).unwrap_or(1)
        };
        Some(LauncherMenuLayout {
            card,
            search,
            body,
            grid,
            first: menu.first,
            capacity,
            shown: capacity.min(menu.matches.len().saturating_sub(menu.first)),
        })
    }

    /// How many rows of tiles the Start menu's grid shows: as many as all
    /// the apps take, from [`MENU_MIN_ROWS`] to [`MENU_MAX_ROWS`], but no
    /// more than fit in the work area, and at least one.
    fn menu_rows(&self) -> i32 {
        let apps = i32::try_from(self.apps.len().div_ceil(MENU_COLUMNS)).unwrap_or(i32::MAX);
        let chrome = MENU_BODY_Y + MENU_INSET;
        let room = self.work_area().height() - 2 * MENU_MARGIN - chrome;
        let fit = (room + TILE_ROW_GAP) / (TILE_HEIGHT + TILE_ROW_GAP);
        apps.clamp(MENU_MIN_ROWS, MENU_MAX_ROWS).min(fit).max(1)
    }

    /// The `Alt+Tab` card and one tile per window, or `None` when closed:
    /// large previews, which shrink alike to fit a narrow screen.
    #[must_use]
    pub fn switcher_layout(&self) -> Option<(Rect, Vec<(WindowId, Rect)>)> {
        let switcher = self.drawn_switcher()?;
        let count = i32::try_from(switcher.order.len()).ok()?.max(1);
        let max_card = self.width - 64;
        let tile_width =
            ((max_card - SWITCHER_PADDING * (count + 1)) / count).clamp(24, SWITCHER_TILE_WIDTH);
        // Never shorter than a tile's header and padding, nor than the
        // screen holds.
        let tile_height = (tile_width * SWITCHER_TILE_HEIGHT / SWITCHER_TILE_WIDTH)
            .max(TILE_HEADER + TILE_PADDING)
            .min(self.height - 2 * SWITCHER_PADDING);
        let card_width = tile_width * count + SWITCHER_PADDING * (count + 1);
        let card_height = tile_height + 2 * SWITCHER_PADDING;
        let card = Rect::new_clamped(
            (self.width - card_width) / 2,
            (self.height - card_height) / 2,
            card_width,
            card_height,
        );
        let tiles = (0..)
            .zip(&switcher.order)
            .map(|(index, &id)| {
                let x = card.x() + SWITCHER_PADDING + index * (tile_width + SWITCHER_PADDING);
                let tile =
                    Rect::new_clamped(x, card.y() + SWITCHER_PADDING, tile_width, tile_height);
                (id, tile)
            })
            .collect();
        Some((card, tiles))
    }

    // ---- Changes from the compositor and the host ----------------------

    fn next_id(&mut self) -> WindowId {
        let id = WindowId(self.next_id);
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    /// Opens a window centered in the work area, or a step down and right
    /// of a window already there, focused and on top: the windows `Show
    /// desktop` minimized stay so.
    pub fn add_window(&mut self, title: impl Into<String>) -> WindowId {
        let taskbar = self.taskbar_layout();
        let previewed = self.preview_before();
        self.leave_desktop();
        self.shown_desktop = None;
        self.focus_panel(None);
        let id = self.next_id();
        let width = DEFAULT_WIDTH
            .min(self.work_area().width() - 2 * 48)
            .max(MIN_WIDTH);
        let height = DEFAULT_HEIGHT
            .min(self.work_area().height() - 2 * 48)
            .max(MIN_HEIGHT);
        let normal = self.open_place(id, width, height);
        let window = Window {
            id,
            title: label(title),
            app_id: String::new(),
            icon: None,
            rect: normal,
            normal,
            placement: Placement::Normal,
            unfullscreen: Placement::Normal,
            minimized: false,
            buffer: None,
            alpha: Alpha::Blended,
            // It eases in from the next tick; drawn without one, it is
            // shown at once.
            shown: Tween::settled(0.0),
            opening: true,
            decorated: true,
            layer: Layer::Window,
            bounds: None,
            min_size: (0, 0),
            max_size: (0, 0),
            draw_state: DrawState::Unseen,
        };
        self.stack(window);
        self.taskbar_order.push(id);
        // A new window's button appears already marked: the mark glides
        // only when focus moves between open windows.
        self.mark_windows = (self.mark_windows.1, Some(id));
        self.mark = Tween::settled(1.0);
        self.relayout();
        self.damage_all_windows_and_taskbar();
        self.reflow_taskbar(taskbar, previewed);
        id
    }

    /// Where window `id`, new and `width` by `height`, opens: centered in
    /// the work area, or while another floating window shown already has
    /// its corner there, [`CASCADE_STEP`] further down and right, up to
    /// [`CASCADE_SLOTS`] steps, kept in the work area.
    fn open_place(&self, id: WindowId, width: i32, height: i32) -> Rect {
        let work = self.work_area();
        let center = (
            work.x() + (work.width() - width) / 2,
            work.y() + (work.height() - height) / 2,
        );
        let taken = |x: i32, y: i32| {
            self.visible_windows().any(|window| {
                window.id != id
                    && window.placement == Placement::Normal
                    && !window.is_panel()
                    && (window.rect.x(), window.rect.y()) == (x, y)
            })
        };
        let place = |slot: i32| {
            (
                between(
                    center.0 + slot * CASCADE_STEP,
                    work.x(),
                    work.right() - width,
                ),
                between(
                    center.1 + slot * CASCADE_STEP,
                    work.y(),
                    work.bottom() - height,
                ),
            )
        };
        let (x, y) = (0..CASCADE_SLOTS)
            .map(place)
            .find(|&(x, y)| !taken(x, y))
            .unwrap_or_else(|| place(0));
        Rect::new_clamped(x, y, width, height)
    }

    /// Sizes a floating window so its app draws `width` by `height`, as
    /// an X11 app asks, within the work area and the smallest frame; one
    /// its app has yet to draw opens again where a new window of that size
    /// would, centered or a step aside from one there. Maximized and
    /// snapped windows, and borderless chrome, keep their size.
    pub fn request_client_size(&mut self, id: WindowId, width: i32, height: i32) {
        if self.is_borderless() {
            return;
        }
        let Some(index) = self.index(id) else {
            return;
        };
        let window = &self.windows[index];
        if window.placement != Placement::Normal {
            return;
        }
        let fresh = window.draw_state == DrawState::Unseen;
        let (rect, titlebar, min_width, min_height, max_width, max_height) = (
            window.rect,
            window.titlebar_height(),
            window.min_width(),
            window.min_height(),
            window.max_width(),
            window.max_height(),
        );
        let work = self.work_area();
        let width = between(
            width,
            min_width.min(work.width()),
            max_width.map_or(work.width(), |max| max.min(work.width())),
        );
        let height = between(
            height.saturating_add(titlebar),
            min_height.min(work.height()),
            max_height.map_or(work.height(), |max| max.min(work.height())),
        );
        let (x, y) = if fresh {
            let place = self.open_place(id, width, height);
            (place.x(), place.y())
        } else {
            (rect.x(), rect.y())
        };
        let rect = Rect::new_clamped(
            between(
                x,
                work.x() - width + KEEP_VISIBLE,
                work.right() - KEEP_VISIBLE,
            ),
            y,
            width,
            height,
        );
        self.set_rect(index, rect, Placement::Normal);
    }

    /// Sets a window's client-declared minimum and maximum content sizes
    /// (`0` on an axis means unbounded). Clamps its floating frame (and
    /// demotes a maximized/snapped window that no longer fits), centering a
    /// newly opened compact dialog in the work area. Returns whether limits
    /// changed.
    pub fn set_size_limits(&mut self, id: WindowId, min: (i32, i32), max: (i32, i32)) -> bool {
        let Some(index) = self.index(id) else {
            return false;
        };
        let min = (min.0.max(0), min.1.max(0));
        let max = (max.0.max(0), max.1.max(0));
        let borderless = self.is_borderless();
        let work = self.work_area();
        let window = &mut self.windows[index];
        if window.min_size == min && window.max_size == max {
            return false;
        }
        window.min_size = min;
        window.max_size = max;
        if borderless || window.is_panel() {
            return true;
        }
        let center = window.draw_state == DrawState::Unseen && (max.0 > 0 || max.1 > 0);
        let clamped_normal = window.clamp_normal(window.normal, work, center);
        if window.placement == Placement::Normal {
            let old = window.rect;
            let clamped = window.clamp_normal(old, work, center);
            if clamped == old {
                // Titlebar buttons (e.g. Maximize) may appear or hide.
                self.damage_frame(old);
            } else {
                self.set_rect(index, clamped, Placement::Normal);
            }
        } else {
            window.normal = clamped_normal;
            if window.allows_size(window.rect.width(), window.rect.height(), work) {
                let old = window.rect;
                self.damage_frame(old);
            } else {
                self.set_rect(index, clamped_normal, Placement::Normal);
            }
        }
        true
    }

    /// Shows an overlay at `rect`, above everything but the switcher.
    pub fn add_overlay(&mut self, rect: Rect) -> WindowId {
        let id = self.next_id();
        self.overlays.push(Overlay {
            id,
            rect,
            buffer: None,
        });
        self.damage.add(rect);
        id
    }

    /// Moves or resizes an overlay, as its app placed it.
    pub fn move_overlay(&mut self, id: WindowId, rect: Rect) {
        let Some(overlay) = self.overlays.iter_mut().find(|overlay| overlay.id == id) else {
            return;
        };
        let old = std::mem::replace(&mut overlay.rect, rect);
        if old != rect {
            self.damage.add(old);
            self.damage.add(rect);
        }
    }

    /// Removes an overlay, after its app hid it.
    pub fn remove_overlay(&mut self, id: WindowId) -> bool {
        let Some(index) = self.overlays.iter().position(|overlay| overlay.id == id) else {
            return false;
        };
        let overlay = self.overlays.remove(index);
        self.damage.add(overlay.rect);
        self.cancel_drag_of(id);
        true
    }

    /// Closes a window for good, after its app went away.
    pub fn remove_window(&mut self, id: WindowId) -> bool {
        let Some(index) = self.index(id) else {
            return false;
        };
        // The taskbar's buttons move, so no hover stays where it was.
        self.clear_hover();
        let taskbar = self.taskbar_layout();
        let previewed = self.preview_before();
        let focused = self.focused() == Some(id);
        let mut window = self.windows.remove(index);
        self.taskbar_order.retain(|&other| other != id);
        self.task_glides
            .retain(|glide| glide.task != Task::Windows(id));
        if window.minimized {
            let area = window.rect.outset(SHADOW_EXTENT);
            self.damage.add(Rect::new_clamped(
                area.x(),
                area.y(),
                area.width(),
                area.height() + MINIMIZE_DROP,
            ));
        } else {
            if let Some(bounds) = window.bounds.take() {
                self.damage_frame(bounds.extent());
            }
            self.damage_frame(window.rect);
            // It fades out where it was, drawn from its last pixels, unless
            // it fills the screen alone.
            if !self.is_borderless() {
                window.shown = Tween::settled(window.shown.toward(1.0, self.now));
                window.opening = false;
                self.closing.push((window, focused));
            }
        }
        if self.switcher.is_some() {
            self.damage_switcher();
        }
        if let Some(switcher) = &mut self.switcher {
            switcher.order.retain(|&other| other != id);
            switcher.selected = switcher
                .selected
                .min(switcher.order.len().saturating_sub(1));
            if switcher.order.is_empty() {
                self.closing_switcher = self.switcher.take();
            }
            self.damage_switcher();
        }
        self.cancel_drag_of(id);
        self.forwarded_keys.retain(|(_, owner)| *owner != id);
        self.damage_focus_and_taskbar();
        self.reflow_taskbar(taskbar, previewed);
        true
    }

    /// Sets a window's app id, which picks its icon and the pinned app
    /// its button stands for.
    pub fn set_app_id(&mut self, id: WindowId, app_id: &str) {
        let taskbar = self.taskbar_layout();
        let previewed = self.preview_before();
        let Some(window) = self.windows.iter_mut().find(|window| window.id == id) else {
            return;
        };
        if window.app_id == app_id {
            return;
        }
        app_id.clone_into(&mut window.app_id);
        if app_id == crate::preview_app::APP_ID && !window.is_panel() {
            self.make_panel(id);
        }
        let Some(window) = self.window(id) else {
            return;
        };
        let (rect, minimized) = (window.rect, window.minimized);
        if !minimized && !self.is_borderless() {
            self.damage.add(Rect::new_clamped(
                rect.x(),
                rect.y(),
                rect.width(),
                TITLEBAR_HEIGHT,
            ));
        }
        self.damage_taskbar();
        self.damage_window_previews();
        self.reflow_taskbar(taskbar, previewed);
    }

    /// Sets the icon a window's app gave it, or none, for its own.
    pub fn set_window_icon(&mut self, id: WindowId, icon: Option<Arc<Pixmap>>) {
        let Some(window) = self.windows.iter_mut().find(|window| window.id == id) else {
            return;
        };
        if window.icon == icon {
            return;
        }
        window.icon = icon;
        let (rect, minimized) = (window.rect, window.minimized);
        if !minimized && !self.is_borderless() {
            self.damage.add(Rect::new_clamped(
                rect.x(),
                rect.y(),
                rect.width(),
                TITLEBAR_HEIGHT,
            ));
        }
        self.damage_taskbar();
        self.damage_window_previews();
    }

    /// Sets a window's title.
    pub fn set_title(&mut self, id: WindowId, title: impl Into<String>) {
        let title = label(title);
        let Some(window) = self.windows.iter_mut().find(|window| window.id == id) else {
            return;
        };
        if window.title == title {
            return;
        }
        window.title = title;
        let rect = window.rect;
        self.damage.add(Rect::new_clamped(
            rect.x(),
            rect.y(),
            rect.width(),
            TITLEBAR_HEIGHT,
        ));
        // A window with no app id takes its button's icon from its title.
        self.damage_taskbar();
        self.damage_window_previews();
    }

    /// Takes a window's new pixels: premultiplied RGBA at the screen's
    /// scale, drawn from the client area's top-left corner. `damage` is
    /// what changed, in the client area's screen pixels; empty means all of
    /// it. Only the visible part of that is damaged on the screen.
    pub fn commit_client_buffer(&mut self, id: WindowId, buffer: Pixmap, damage: &[Rect]) -> bool {
        let Some(index) = self.index(id) else {
            return self.commit_overlay_buffer(id, buffer, damage);
        };
        let window = &mut self.windows[index];
        let resized = window
            .buffer
            .as_ref()
            .is_none_or(|old| old.width() != buffer.width() || old.height() != buffer.height());
        window.buffer = Some(buffer);
        window.alpha = Alpha::Blended;
        window.draw_state = DrawState::Drawn;
        self.damage_client_buffer(id, if resized { &[] } else { damage });
        true
    }

    /// A window's pixels, to change in place; then
    /// [`Self::damage_client_buffer`] shows what changed. `None` for a
    /// window without pixels, or an overlay.
    pub fn client_buffer_mut(&mut self, id: WindowId) -> Option<&mut Pixmap> {
        let index = self.index(id)?;
        self.windows[index].buffer.as_mut()
    }

    /// Notes whether every pixel of a window's pixels is opaque, as its
    /// app's buffer format says; a new buffer is not, until said.
    pub fn set_client_opaque(&mut self, id: WindowId, opaque: bool) {
        if let Some(index) = self.index(id) {
            self.windows[index].alpha = if opaque {
                Alpha::Opaque
            } else {
                Alpha::Blended
            };
        }
    }

    /// Damages what of `damage`, in the client area's screen pixels, of a
    /// window's pixels shows on the screen; empty means all of it.
    pub fn damage_client_buffer(&mut self, id: WindowId, damage: &[Rect]) {
        let Some(index) = self.index(id) else {
            return;
        };
        self.damage_window_previews();
        if !self.visible_windows().any(|window| window.id == id) {
            return;
        }
        let client = self.client_rect(&self.windows[index]);
        if damage.is_empty() {
            self.damage.add(client);
        } else {
            for rect in damage {
                if let Some(rect) = rect.translate(client.x(), client.y()).intersect(client) {
                    self.damage.add(rect);
                }
            }
        }
    }

    /// Drops a window's pixels after its app took them away, keeping its
    /// frame, place and state; `false` when it had none.
    pub fn clear_client_buffer(&mut self, id: WindowId) -> bool {
        let Some(index) = self.index(id) else {
            return false;
        };
        let visible = self.visible_windows().any(|window| window.id == id);
        let client = self.client_rect(&self.windows[index]);
        let window = &mut self.windows[index];
        window.alpha = Alpha::Blended;
        if window.buffer.take().is_none() {
            return false;
        }
        self.damage_window_previews();
        if visible {
            self.damage.add(client);
        }
        true
    }

    fn commit_overlay_buffer(&mut self, id: WindowId, buffer: Pixmap, damage: &[Rect]) -> bool {
        let Some(overlay) = self.overlays.iter_mut().find(|overlay| overlay.id == id) else {
            return false;
        };
        let rect = overlay.rect;
        let resized = overlay
            .buffer
            .as_ref()
            .is_none_or(|old| old.width() != buffer.width() || old.height() != buffer.height());
        overlay.buffer = Some(buffer);
        // Drawn clipped to its rectangle: the whole of it covers both the
        // old buffer's extent and the new one's.
        if resized || damage.is_empty() {
            self.damage.add(rect);
        } else {
            for part in damage {
                if let Some(part) = part.translate(rect.x(), rect.y()).intersect(rect) {
                    self.damage.add(part);
                }
            }
        }
        true
    }

    /// Switches the theme live. A bare `light` or `dark` flips only the
    /// scheme, keeping configured palettes and chrome.
    pub fn set_theme(&mut self, theme: Theme) {
        self.theme.apply_update(theme);
        let old = std::mem::replace(&mut self.style, ShellStyle::resolve(&self.theme));
        let relaid = (old.chrome, old.window_controls, old.taskbar)
            != (
                self.style.chrome,
                self.style.window_controls,
                self.style.taskbar,
            );
        if relaid {
            self.clear_chrome_interaction();
        }
        if self.style.reduced_motion && !old.reduced_motion {
            self.finish_animations();
        }
        self.relayout();
        self.damage.add_all();
    }

    /// Records who drives the Seat.
    pub const fn set_mode(&mut self, mode: SeatMode) {
        self.mode = mode;
    }

    /// Restores, focuses and raises a window; `false` when there is none.
    pub fn focus_window(&mut self, id: WindowId) -> bool {
        if self.index(id).is_none() {
            return false;
        }
        self.raise(id);
        true
    }

    /// Minimizes a window to the taskbar, as its app asked.
    pub fn minimize_window(&mut self, id: WindowId) {
        if self.window(id).is_some_and(|window| !window.minimized) {
            self.minimize(id);
        }
    }

    /// Maximizes or restores a window, as its app asked; a full-screen
    /// one does so when it leaves full screen.
    pub fn set_maximized(&mut self, id: WindowId, maximized: bool) {
        let Some(index) = self.index(id) else {
            return;
        };
        let window = &mut self.windows[index];
        let placement = window.placement;
        if placement == Placement::Fullscreen {
            if maximized {
                window.unfullscreen = Placement::Maximized;
            } else if window.unfullscreen == Placement::Maximized {
                window.unfullscreen = Placement::Normal;
            }
        } else if maximized && placement != Placement::Maximized {
            self.place(id, Placement::Maximized);
        } else if !maximized && placement == Placement::Maximized {
            self.place(id, Placement::Normal);
        }
    }

    /// Makes a window fill the screen, framed by nothing, or puts it back
    /// where it was before, as its app asked.
    pub fn set_fullscreen(&mut self, id: WindowId, fullscreen: bool) {
        let Some(window) = self.window(id) else {
            return;
        };
        if fullscreen && window.placement != Placement::Fullscreen {
            self.place(id, Placement::Fullscreen);
        } else if !fullscreen && window.placement == Placement::Fullscreen {
            self.place(id, window.unfullscreen);
        }
    }

    /// Whether the focused window is full screen, so it covers the
    /// taskbar, which neither shows nor takes the pointer.
    #[must_use]
    pub fn taskbar_covered(&self) -> bool {
        self.focused()
            .and_then(|id| self.window(id))
            .is_some_and(|window| window.placement == Placement::Fullscreen)
    }

    /// Whether a window's frame is being dragged to a new size.
    #[must_use]
    pub fn is_resizing(&self, id: WindowId) -> bool {
        matches!(self.drag, Some(Drag::Resize { id: resized, .. }) if resized == id)
    }

    /// Sets whether the shell draws a window's frame, as its app chose: an
    /// app that draws its own fills the whole frame, which keeps its place
    /// and size.
    pub fn set_decorated(&mut self, id: WindowId, decorated: bool) {
        let Some(index) = self.index(id) else {
            return;
        };
        let window = &mut self.windows[index];
        if window.decorated == decorated {
            return;
        }
        window.decorated = decorated;
        let (rect, minimized) = (window.rect, window.minimized);
        if matches!(self.hover, Some(Hover::Button(hovered, _)) if hovered == id) {
            self.clear_hover();
        }
        if matches!(self.drag, Some(Drag::Button(pressed, _)) if pressed == id) {
            self.drag = None;
        }
        // The frame keeps its size, but an undecorated one may be shorter.
        self.relayout();
        if !minimized {
            self.damage_frame(rect);
        }
    }

    /// Starts moving a window with the pointer, as its app asked when its
    /// own titlebar was pressed: as dragging the shell's titlebar does,
    /// tearing it off a maximized or snapped place and snapping it where
    /// it is released. `false`, changing nothing, in borderless chrome or
    /// for a window that isn't shown or is the Quick Look panel.
    pub fn begin_move(&mut self, id: WindowId) -> bool {
        let Some(rect) = self
            .shown_window(id)
            .filter(|window| window.placement != Placement::Fullscreen)
            .map(|window| window.rect)
        else {
            return false;
        };
        self.raise(id);
        let (x, y) = self.pointer;
        self.last_click = None;
        self.drag = Some(Drag::Move {
            id,
            grab: (x - rect.x(), y - rect.y()),
            start: (x, y),
            moved: false,
        });
        true
    }

    /// Starts resizing a floating window's `edges` with the pointer, as
    /// its app asked when its own frame's edge was pressed. `false`,
    /// changing nothing, in borderless chrome or for a window that isn't
    /// shown or floating, or is the Quick Look panel.
    pub fn begin_resize(&mut self, id: WindowId, edges: ResizeEdges) -> bool {
        let Some(rect) = self
            .shown_window(id)
            .filter(|window| window.placement == Placement::Normal && window.is_resizable())
            .map(|window| window.rect)
        else {
            return false;
        };
        self.raise(id);
        self.last_click = None;
        self.cursor = edges.cursor();
        self.drag = Some(Drag::Resize {
            id,
            edges,
            from: rect,
            start: self.pointer,
        });
        true
    }

    /// A window not minimized, outside borderless chrome: one the pointer
    /// can move. Never the Quick Look panel, which stays centered.
    fn shown_window(&self, id: WindowId) -> Option<&Window> {
        if self.is_borderless() {
            return None;
        }
        self.window(id)
            .filter(|window| !window.minimized && !window.is_panel())
    }

    /// Sets what the Start menu offers, in its order: the apps but those
    /// whose entries say `NoDisplay`, which still open files.
    pub fn set_apps(&mut self, apps: Vec<AppEntry>) {
        let taskbar = self.taskbar_layout();
        let previewed = self.preview_before();
        self.damage_menu_card();
        let shown: Vec<AppEntry> = apps.iter().filter(|app| !app.no_display).cloned().collect();
        self.app_keys = shown.iter().map(AppKey::new).collect();
        self.apps = shown;
        self.find_matches();
        if let Some(menu) = &mut self.launcher_menu {
            menu.hovered = None;
        }
        self.keep_selection_listed();
        self.damage_menu_card();
        self.set_file_handlers(apps);
        self.reflow_taskbar(taskbar, previewed);
    }

    /// Forgets held buttons, keys, drags, the switcher and the Start menu,
    /// when someone else takes over the Seat mid-gesture.
    pub fn reset_input(&mut self) {
        self.end_region_screenshot();
        self.dismiss_switcher();
        self.close_launcher_menu();
        self.close_control_center();
        self.close_task_preview();
        self.reset_desktop_input();
        match self.drag {
            Some(Drag::Button(id, button)) => self.damage_button(id, button),
            Some(Drag::Pill { .. }) => self.damage_taskbar(),
            Some(Drag::Tile { index, .. }) => self.damage_menu_item(index),
            _ => self.end_desktop_drag(),
        }
        self.drag = None;
        self.scrolled = (0, 0);
        self.set_snap_preview(None);
        self.clear_hover();
        self.tooltip.cancel();
        self.modifiers = Modifiers::default();
        self.forwarded_keys.clear();
        self.last_click = None;
    }

    /// Lets go of the pointer an app holds, as its drag takes it: the
    /// release that ends the drag goes to the drag, never to the shell.
    pub fn release_client_pointer(&mut self) {
        if matches!(self.drag, Some(Drag::Client { .. })) {
            self.drag = None;
        }
    }

    /// Updates the taskbar clock, such as `14:05`, the full date its
    /// tooltip shows, such as `Friday, 11 December 2026`, and the day it
    /// is, counted from 1 January 1970, which its calendar marks.
    pub fn set_clock(&mut self, text: impl Into<String>, date: impl Into<String>, today: i64) {
        self.date = label(date);
        self.set_today(today);
        let text = label(text);
        if self.clock != text {
            self.clock = text;
            if let Some(clock) = self.taskbar_layout().and_then(|layout| layout.clock) {
                self.damage.add(clock);
            }
        }
    }

    /// Resizes the screen. Maximized and snapped windows refit, floating
    /// ones stay reachable.
    pub fn resize_viewport(&mut self, width: u16, height: u16) {
        self.width = i32::from(width).max(1);
        self.height = i32::from(height).max(1);
        self.clear_chrome_interaction();
        self.damage.resize(width, height);
        self.popup_damage.resize(width, height);
        self.relayout();
    }

    fn clear_chrome_interaction(&mut self) {
        // What the pointer, a drag, the switcher or the Start menu pointed
        // at moved or is gone. An app keeps the pointer it holds.
        self.switcher = None;
        self.closing_switcher = None;
        self.launcher_menu = None;
        self.closing_menu = None;
        self.control_center.reset();
        self.task_preview.reset();
        self.preview_due = None;
        self.region = None;
        self.desktop.menu_closed();
        self.menu_rise = Rise::default();
        self.switcher_shown = Tween::settled(0.0);
        self.snap_preview = None;
        self.snap_drawn = None;
        self.snap_shown = Tween::settled(0.0);
        self.hover = None;
        self.tooltip.cancel();
        self.cursor = DEFAULT_CURSOR;
        if !matches!(self.drag, Some(Drag::Client { .. })) {
            self.end_desktop_drag();
            self.drag = None;
        }
    }

    /// Returns what changed since the last call: empty when idle.
    pub fn take_damage(&mut self) -> Vec<Rect> {
        self.sync_tooltip();
        let cards: Vec<Rect> = self
            .drawn_launcher_menu()
            .map(|(_, layout)| layout.card)
            .into_iter()
            .chain(self.switcher_layout().map(|(card, _)| card))
            .chain(
                self.drawn_control_center()
                    .map(|(_, layout, _)| layout.card),
            )
            .chain(self.drawn_task_preview().map(|(_, layout, _)| layout.card))
            .collect();
        let behind_a_card = self
            .damage
            .rects()
            .iter()
            .any(|rect| cards.iter().any(|card| rect.intersect(*card).is_some()));
        if behind_a_card {
            self.backdrop_revision = self.backdrop_revision.wrapping_add(1);
        }
        for rect in self.popup_damage.take() {
            self.damage.add(rect);
        }
        self.damage.take()
    }

    /// Changes each time what is behind an open popup's card changes, as
    /// [`Self::take_damage`] hands it out: their frosted glass is kept only
    /// while it stays the same.
    #[must_use]
    pub const fn backdrop_revision(&self) -> u64 {
        self.backdrop_revision
    }

    // ---- Input -----------------------------------------------------------

    /// Handles one viewer or agent input event at `now`. A press or a key
    /// puts the tooltip away; anything else lets the pointer rest on what
    /// it is over now, whose tooltip shows after a while.
    pub fn handle_input(&mut self, event: &InputEvent, now: Instant) -> Option<ShellAction> {
        self.handle_input_with(event, now, &|_, _, _| true)
    }

    /// [`Self::handle_input`], asking `client_hit` whether a window's client
    /// area accepts pointer input at a client-local point so transparent
    /// regions let input pass through to windows or the desktop underneath.
    pub fn handle_input_with(
        &mut self,
        event: &InputEvent,
        now: Instant,
        client_hit: &dyn Fn(WindowId, i32, i32) -> bool,
    ) -> Option<ShellAction> {
        let action = match self.region_input(event) {
            ControlFlow::Break(action) => action,
            ControlFlow::Continue(()) => self.dispatch_input(event, now, client_hit),
        };
        match event {
            InputEvent::PointerDown { .. }
            | InputEvent::KeyDown { .. }
            | InputEvent::KeyUp { .. } => {
                self.tooltip.cancel();
            }
            InputEvent::PointerMove { .. }
            | InputEvent::PointerUp { .. }
            | InputEvent::Wheel { .. } => {
                let target = self.tooltip_target();
                self.tooltip.hover(target, now);
            }
        }
        action
    }

    /// Hands `event` to what handles its kind.
    fn dispatch_input(
        &mut self,
        event: &InputEvent,
        now: Instant,
        client_hit: &dyn Fn(WindowId, i32, i32) -> bool,
    ) -> Option<ShellAction> {
        match event {
            InputEvent::PointerMove { x, y } => {
                self.pointer_move(i32::from(*x), i32::from(*y), now, client_hit)
            }
            InputEvent::PointerDown { x, y, button } => {
                self.pointer_down(i32::from(*x), i32::from(*y), *button, now, client_hit)
            }
            InputEvent::PointerUp { x, y, button } => {
                self.pointer_up(i32::from(*x), i32::from(*y), *button, now, client_hit)
            }
            InputEvent::Wheel {
                x,
                y,
                dx,
                dy,
                continuous,
            } => self.wheel(
                i32::from(*x),
                i32::from(*y),
                (*dx, *dy),
                *continuous,
                client_hit,
            ),
            InputEvent::KeyDown { keysym, code } => self.key_down(code, *keysym, now, client_hit),
            InputEvent::KeyUp { code, .. } => self.key_up(code),
        }
    }

    fn pointer_move(
        &mut self,
        x: i32,
        y: i32,
        now: Instant,
        client_hit: &dyn Fn(WindowId, i32, i32) -> bool,
    ) -> Option<ShellAction> {
        let pressed = (
            self.pressed_pill(),
            self.pressed_tile(),
            self.pressed_control(),
        );
        let old_ghost = self.drag_ghost().map(|ghost| ghost.rect);
        self.pointer = (x, y);
        // A held taskbar button, Start menu app or Control Center button looks
        // let go while the pointer is off it, and pressed again back on it.
        if (
            self.pressed_pill(),
            self.pressed_tile(),
            self.pressed_control(),
        ) != pressed
        {
            self.damage_held();
        }
        match self.drag {
            Some(Drag::Move { .. }) => {
                self.drag_move(x, y);
                None
            }
            Some(Drag::Resize {
                id,
                edges,
                from,
                start,
            }) => {
                self.drag_resize(id, edges, from, (x - start.0, y - start.1));
                None
            }
            Some(Drag::Button(..) | Drag::Control(_)) => None,
            Some(Drag::VolumeSlider) => self.slide_volume(x),
            Some(
                Drag::Tile { .. }
                | Drag::LauncherApp { .. }
                | Drag::PinnedApp { .. }
                | Drag::Marquee { .. }
                | Drag::DesktopItems { .. },
            ) => {
                self.drag_desktop(x, y, old_ghost);
                None
            }
            Some(Drag::Pill { .. }) => {
                self.drag_pill(x);
                None
            }
            Some(Drag::Client { id, .. }) => self.pointer_action(id, x, y),
            None => {
                let hit = self.hit_test_with(x, y, client_hit);
                self.update_hover(hit);
                // Nothing beneath the Properties card follows the pointer.
                if self.desktop_properties().is_some() {
                    return None;
                }
                if hit != Hit::ContextMenu {
                    self.hover_menu_row(x, y);
                }
                self.hover_control_center(x, y);
                self.hover_task_preview(x, y, now);
                self.hover_context_menu(x, y, now);
                match hit {
                    Hit::Window(id, Part::Client) | Hit::Overlay(id) => {
                        self.pointer_action(id, x, y)
                    }
                    _ => None,
                }
            }
        }
    }

    /// A primary press on the taskbar's `hit` at `x`, `y`: the launcher
    /// opens and closes the Start menu, the clock the Control Center, and `Show desktop` shows the desktop or the windows
    /// again; an app's button is held, to act on release or be dragged
    /// along the bar.
    fn press_taskbar(&mut self, hit: Hit, (x, y): (i32, i32)) {
        self.close_task_preview();
        match hit {
            Hit::Launcher => self.toggle_launcher_menu(),
            Hit::Clock => self.toggle_control_center(),
            Hit::ShowDesktop => self.toggle_show_desktop(),
            Hit::Pinned(index) => {
                if let Some(app) = self.pinned_app(index).cloned() {
                    self.drag = Some(Drag::PinnedApp {
                        index,
                        app,
                        start: (x, y),
                        dragging: false,
                    });
                }
            }
            Hit::Pill(id) => {
                let Some(pill) = self
                    .taskbar_layout()
                    .and_then(|layout| layout.task(Task::Windows(id)))
                else {
                    return;
                };
                self.drag = Some(Drag::Pill {
                    id,
                    start_x: x,
                    grab_x: x - pill.x(),
                    current_x: x,
                    dragging: false,
                });
                self.damage.add(pill);
            }
            _ => {}
        }
    }

    fn pointer_down(
        &mut self,
        x: i32,
        y: i32,
        button: MouseButton,
        now: Instant,
        client_hit: &dyn Fn(WindowId, i32, i32) -> bool,
    ) -> Option<ShellAction> {
        self.pointer = (x, y);
        match &mut self.drag {
            Some(Drag::Client { id, buttons }) => {
                *buttons |= button_bit(button);
                let id = *id;
                return self.pointer_action(id, x, y);
            }
            Some(_) => return None,
            None => {}
        }
        let hit = self.hit_test_with(x, y, client_hit);
        if let Hit::Switcher(tile) = hit {
            self.press_switcher(tile, button);
            return None;
        }
        if let ControlFlow::Break(action) = self.press_desktop_popups(hit, (x, y), button, now) {
            return action;
        }
        if let ControlFlow::Break(action) = self.press_control_center(hit, (x, y), button) {
            return action;
        }
        if let ControlFlow::Break(action) = self.press_task_preview(hit, button) {
            return action;
        }
        if self.launcher_menu.is_some() {
            match hit {
                Hit::Menu => return self.press_menu(x, y, button),
                // The launcher toggles it, below.
                Hit::Launcher => {}
                // A press elsewhere dismisses it, and then does what it
                // does.
                _ => self.close_launcher_menu(),
            }
        }
        if let Hit::Window(id, _) = hit {
            self.raise(id);
        }
        // An overlay takes the press, as a window's app does, but never
        // the focus.
        if let Hit::Window(id, Part::Client) | Hit::Overlay(id) = hit {
            self.drag = Some(Drag::Client {
                id,
                buttons: button_bit(button),
            });
            return self.pointer_action(id, x, y);
        }
        if let Hit::Desktop | Hit::DesktopIcon(_) = hit {
            return self.press_desktop(hit, (x, y), button, now);
        }
        if button == MouseButton::Right {
            self.open_taskbar_menu(hit, x);
            return None;
        }
        if button != MouseButton::Left {
            return None;
        }
        match hit {
            Hit::Launcher | Hit::Pinned(_) | Hit::Clock | Hit::ShowDesktop | Hit::Pill(_) => {
                self.press_taskbar(hit, (x, y));
                None
            }
            Hit::ContextMenu
            | Hit::ControlCenter
            | Hit::TaskPreview(_)
            | Hit::Menu
            | Hit::Switcher(_)
            | Hit::Taskbar
            | Hit::Desktop
            | Hit::DesktopIcon(_)
            | Hit::Window(_, Part::Client)
            | Hit::Overlay(_) => None,
            Hit::Window(id, Part::Button(button)) => {
                self.drag = Some(Drag::Button(id, button));
                self.damage_button(id, button);
                None
            }
            Hit::Window(id, Part::Resize(edges)) => {
                let from = self.window(id)?.rect;
                self.drag = Some(Drag::Resize {
                    id,
                    edges,
                    from,
                    start: (x, y),
                });
                None
            }
            Hit::Window(id, Part::Titlebar) => {
                self.press_titlebar(id, (x, y), now);
                None
            }
        }
    }

    /// A press on window `id`'s titlebar at `x`, `y` at `now`: the second
    /// of a double click maximizes or restores it; else a move starts.
    fn press_titlebar(&mut self, id: WindowId, (x, y): (i32, i32), now: Instant) {
        let double = self.last_click.take().is_some_and(|(at, (cx, cy), last)| {
            last == id
                && now.saturating_duration_since(at) <= DOUBLE_CLICK
                && (cx - x).abs() <= DOUBLE_CLICK_SLOP
                && (cy - y).abs() <= DOUBLE_CLICK_SLOP
        });
        if double {
            self.toggle_maximize(id);
        } else if let Some(rect) = self.window(id).map(|window| window.rect) {
            self.last_click = Some((now, (x, y), id));
            self.drag = Some(Drag::Move {
                id,
                grab: (x - rect.x(), y - rect.y()),
                start: (x, y),
                moved: false,
            });
        }
    }

    /// A press with `button` on the open switcher's card: the primary one
    /// on a `tile` shows its window at once, restored if minimized, and
    /// closes the switcher; anywhere else on it, nothing happens.
    fn press_switcher(&mut self, tile: Option<WindowId>, button: MouseButton) {
        if button == MouseButton::Left
            && let Some(id) = tile
        {
            self.dismiss_switcher();
            self.raise(id);
        }
    }

    fn pointer_up(
        &mut self,
        x: i32,
        y: i32,
        button: MouseButton,
        now: Instant,
        client_hit: &dyn Fn(WindowId, i32, i32) -> bool,
    ) -> Option<ShellAction> {
        self.pointer = (x, y);
        if let Some(Drag::Client { id, buttons }) = self.drag {
            let bit = button_bit(button);
            // A release whose press the app never saw stays with the shell.
            if buttons & bit == 0 {
                return None;
            }
            let held = buttons & !bit;
            let action = self.pointer_action(id, x, y);
            if held == 0 {
                self.drag = None;
                let hit = self.hit_test_with(x, y, client_hit);
                self.update_hover(hit);
            } else {
                self.drag = Some(Drag::Client { id, buttons: held });
            }
            return action;
        }
        // Only the primary button works the chrome.
        if button != MouseButton::Left {
            return None;
        }
        if let Some(
            Drag::LauncherApp { .. }
            | Drag::PinnedApp { .. }
            | Drag::Marquee { .. }
            | Drag::DesktopItems { .. },
        ) = self.drag
        {
            let action = self.drop_desktop(x, y, now);
            let hit = self.hit_test_with(x, y, client_hit);
            self.update_hover(hit);
            return action;
        }
        let action = match self.drag.take() {
            Some(Drag::Move { id, .. }) => {
                if let Some(target) = self.snap_preview {
                    self.set_snap_preview(None);
                    let placement = self.snap_placement(target);
                    self.place(id, placement);
                }
                None
            }
            Some(
                Drag::Resize { .. }
                | Drag::Client { .. }
                | Drag::LauncherApp { .. }
                | Drag::PinnedApp { .. }
                | Drag::Marquee { .. }
                | Drag::DesktopItems { .. },
            )
            | None => None,
            Some(Drag::VolumeSlider) => {
                // The thumb settles, and loses its light let go off it.
                self.damage_control_center();
                self.hover_control_center(x, y);
                None
            }
            Some(Drag::Control(part)) => self.release_control(part, x, y),
            Some(Drag::Pill {
                id,
                grab_x,
                current_x,
                dragging,
                ..
            }) => {
                self.damage_taskbar();
                if dragging {
                    self.settle_pill(id, grab_x, current_x);
                    None
                } else if self.hit_test(x, y) == Hit::Pill(id) {
                    // Pressed and released over it: a click. Slid off, it
                    // is let go.
                    self.click_task(Task::Windows(id))
                } else {
                    None
                }
            }
            Some(Drag::Tile { index, .. }) => {
                self.damage_menu_item(index);
                let layout = self.launcher_menu_layout();
                if layout.and_then(|layout| layout.item_at(x, y)) == Some(index) {
                    self.launch_match(index)
                } else {
                    None
                }
            }
            Some(Drag::Button(id, button)) => {
                self.damage_button(id, button);
                let released_over = self.hit_test(x, y) == Hit::Window(id, Part::Button(button));
                if released_over {
                    self.press_button(id, button)
                } else {
                    None
                }
            }
        };
        let hit = self.hit_test_with(x, y, client_hit);
        self.update_hover(hit);
        action
    }

    /// A wheel turned, or a touchpad scrolled, at `x`, `y`, by `dx` and
    /// `dy`, across and down: over the open Start menu it scrolls its apps
    /// by rows; over the desktop it scrolls off-screen icon columns;
    /// elsewhere it goes to the app under it.
    fn wheel(
        &mut self,
        x: i32,
        y: i32,
        (dx, dy): (i32, i32),
        continuous: bool,
        client_hit: &dyn Fn(WindowId, i32, i32) -> bool,
    ) -> Option<ShellAction> {
        if self.drag.is_none() {
            if self.context_menu().is_some() {
                if dy != 0 {
                    self.scroll_context_menu(x, y, dy);
                }
                return None;
            }
            match self.hit_test_with(x, y, client_hit) {
                Hit::Menu => {
                    let (_, step_y) = self.scroll_steps((dx, dy), continuous);
                    for _ in 0..step_y.unsigned_abs().min(MAX_SCROLL_STEPS) {
                        self.scroll_menu(step_y > 0);
                    }
                    return None;
                }
                Hit::ControlCenter
                    if self.control_center_layout().is_some_and(|layout| {
                        layout
                            .volume
                            .mute
                            .union(layout.volume.percent)
                            .contains(x, y)
                    }) =>
                {
                    return self.wheel_volume((dx, dy), continuous);
                }
                Hit::Desktop | Hit::DesktopIcon(_) => {
                    let (step_x, step_y) = self.scroll_steps((dx, dy), continuous);
                    let steps = if step_x != 0 { step_x } else { step_y };
                    for _ in 0..steps.unsigned_abs().min(MAX_SCROLL_STEPS) {
                        self.scroll_desktop(steps > 0);
                    }
                    return None;
                }
                _ => {}
            }
        }
        self.forward_pointer(x, y, client_hit)
    }

    /// A wheel or touchpad over the Control Center's volume row nudges
    /// the volume: up, away from the person, is louder.
    fn wheel_volume(&mut self, delta: (i32, i32), continuous: bool) -> Option<ShellAction> {
        let (_, steps) = self.scroll_steps(delta, continuous);
        self.nudge_volume(-steps)
    }

    /// The shell's rows or columns a scroll steps by, across and down: a
    /// wheel's one a notch, a touchpad's one per [`SCROLL_STEP`] pixels.
    fn scroll_steps(&mut self, (dx, dy): (i32, i32), continuous: bool) -> (i32, i32) {
        if continuous {
            (
                scroll_steps(&mut self.scrolled.0, dx),
                scroll_steps(&mut self.scrolled.1, dy),
            )
        } else {
            (dx.signum(), dy.signum())
        }
    }

    fn forward_pointer(
        &self,
        x: i32,
        y: i32,
        client_hit: &dyn Fn(WindowId, i32, i32) -> bool,
    ) -> Option<ShellAction> {
        match self.drag {
            Some(Drag::Client { id, .. }) => self.pointer_action(id, x, y),
            Some(_) => None,
            None => match self.hit_test_with(x, y, client_hit) {
                Hit::Window(id, Part::Client) | Hit::Overlay(id) => self.pointer_action(id, x, y),
                _ => None,
            },
        }
    }

    /// Where a window's or an overlay's app is drawn now, during a glide
    /// too: used for hit-testing and pointer coordinates so clicks match
    /// what the person sees on screen.
    fn drawn_client_area(&self, id: WindowId) -> Option<Rect> {
        self.window(id)
            .map(|window| self.drawn_client_rect(window))
            .or_else(|| self.overlay(id).map(Overlay::rect))
    }

    /// The window or overlay whose app draws at screen point `x`, `y`, with
    /// the point in its client area: where something dropped there lands.
    #[must_use]
    pub fn client_at(&self, x: i32, y: i32) -> Option<(WindowId, i32, i32)> {
        self.client_at_with(x, y, &|_, _, _| true)
    }

    /// [`Self::client_at`], skipping windows whose client area rejects the
    /// point according to `client_hit`.
    #[must_use]
    pub fn client_at_with(
        &self,
        x: i32,
        y: i32,
        client_hit: &dyn Fn(WindowId, i32, i32) -> bool,
    ) -> Option<(WindowId, i32, i32)> {
        let (Hit::Window(id, Part::Client) | Hit::Overlay(id)) =
            self.hit_test_with(x, y, client_hit)
        else {
            return None;
        };
        let client = self.drawn_client_area(id)?;
        Some((id, x - client.x(), y - client.y()))
    }

    fn pointer_action(&self, id: WindowId, x: i32, y: i32) -> Option<ShellAction> {
        let client = self.drawn_client_area(id)?;
        Some(ShellAction::Pointer {
            window: id,
            x: x - client.x(),
            y: y - client.y(),
        })
    }

    fn key_down(
        &mut self,
        code: &str,
        keysym: u32,
        now: Instant,
        client_hit: &dyn Fn(WindowId, i32, i32) -> bool,
    ) -> Option<ShellAction> {
        self.modifiers.update(code, true);
        // Escape drops what a drag on the desktop carries, where it was;
        // it reaches no window while one is under way.
        if code == "Escape"
            && matches!(
                self.drag,
                Some(
                    Drag::DesktopItems { .. }
                        | Drag::Marquee { .. }
                        | Drag::LauncherApp { .. }
                        | Drag::PinnedApp { .. }
                )
            )
        {
            self.end_desktop_drag();
            self.drag = None;
            let (x, y) = self.pointer;
            let hit = self.hit_test_with(x, y, client_hit);
            self.update_hover(hit);
            return None;
        }
        // Screenshots are taken over anything but a single app's screen;
        // `Ctrl+Shift+4` by its key, whatever Shift makes it type.
        if !self.is_borderless() {
            if code == "PrintScreen" {
                return Some(ShellAction::Screenshot(None));
            }
            if code == "Digit4" && self.modifiers.ctrl.held() && self.modifiers.shift.held() {
                self.begin_region_screenshot();
                return None;
            }
        }
        // The Properties card takes every key, then an open context menu,
        // then the open Start menu; none reaches a window. Escape closes
        // the Control Center.
        if self.desktop_properties().is_some() {
            return self.desktop_properties_key(code);
        }
        if self.context_menu().is_some() {
            return self.context_menu_key(code, now);
        }
        if self.control_center.is_open()
            && let ControlFlow::Break(action) = self.control_center_key(code)
        {
            return action;
        }
        if self.launcher_menu.is_some() {
            return self.menu_key(code, keysym);
        }
        if self.is_borderless() {
            return self.forward_key_down(code);
        }
        if code == "Escape" && self.task_preview.is_open() {
            self.close_task_preview();
            return None;
        }
        let focused = self.focused();
        match code {
            "Tab" if self.modifiers.alt.held() => {
                self.cycle_switcher();
                None
            }
            "Escape" if self.switcher.is_some() => {
                self.dismiss_switcher();
                None
            }
            "ArrowLeft" | "ArrowRight" if self.switcher.is_some() => {
                self.step_switcher(code == "ArrowLeft");
                None
            }
            _ if self.switcher.is_some() => None,
            "F4" if self.modifiers.alt.held() => focused.map(ShellAction::Close),
            "ArrowLeft" | "ArrowRight" | "ArrowUp" | "ArrowDown" if self.modifiers.logo.held() => {
                if let Some(id) = focused {
                    self.logo_arrow(id, code);
                }
                None
            }
            "KeyD" if self.modifiers.logo.held() => {
                self.toggle_show_desktop();
                None
            }
            _ if focused.is_none() && self.desktop_active() => self.desktop_key(code, keysym),
            _ => self.forward_key_down(code),
        }
    }

    fn forward_key_down(&mut self, code: &str) -> Option<ShellAction> {
        // A held key repeats into the window that saw its press, even after
        // focus moved, so that window also gets its release. A closed
        // window's keys were dropped with it.
        if let Some(&(_, window)) = self.forwarded_keys.iter().find(|(held, _)| held == code) {
            return Some(ShellAction::Key { window });
        }
        let window = self.focused()?;
        if self.forwarded_keys.len() >= MAX_FORWARDED_KEYS {
            self.forwarded_keys.remove(0);
        }
        self.forwarded_keys.push((code.to_owned(), window));
        Some(ShellAction::Key { window })
    }

    fn key_up(&mut self, code: &str) -> Option<ShellAction> {
        self.modifiers.update(code, false);
        let alt_released = matches!(code, "AltLeft" | "AltRight") && !self.modifiers.alt.held();
        if alt_released && let Some(id) = self.dismiss_switcher() {
            self.raise(id);
        }
        // A release pairs with its press and returns to the same window.
        let index = self
            .forwarded_keys
            .iter()
            .position(|(held, _)| held == code)?;
        let (_, window) = self.forwarded_keys.remove(index);
        self.window(window)
            .is_some()
            .then_some(ShellAction::Key { window })
    }

    // ---- Behaviors ---------------------------------------------------------

    fn hit_test(&self, x: i32, y: i32) -> Hit {
        self.hit_test_with(x, y, &|_, _, _| true)
    }

    fn hit_test_with(
        &self,
        x: i32,
        y: i32,
        client_hit: &dyn Fn(WindowId, i32, i32) -> bool,
    ) -> Hit {
        if self.switcher.is_some()
            && let Some((card, tiles)) = self.switcher_layout()
            && card.contains(x, y)
        {
            let tile = tiles.into_iter().find(|(_, tile)| tile.contains(x, y));
            return Hit::Switcher(tile.map(|(id, _)| id));
        }
        if self.context_menu().is_some_and(|menu| menu.contains(x, y)) {
            return Hit::ContextMenu;
        }
        if self
            .control_center_layout()
            .is_some_and(|layout| layout.card.contains(x, y))
        {
            return Hit::ControlCenter;
        }
        if let Some(layout) = self.task_preview_layout()
            && layout.card.contains(x, y)
        {
            return Hit::TaskPreview(layout.part_at(x, y));
        }
        if self
            .launcher_menu_layout()
            .is_some_and(|layout| layout.card.contains(x, y))
        {
            return Hit::Menu;
        }
        if let Some(overlay) = self
            .overlays
            .iter()
            .rev()
            .find(|overlay| overlay.rect.contains(x, y))
        {
            return Hit::Overlay(overlay.id);
        }
        // Laid out only under the pointer: most moves cross the desktop.
        if !self.taskbar_covered()
            && self.taskbar_bar().is_some_and(|bar| bar.contains(x, y))
            && let Some(layout) = self.taskbar_layout()
        {
            if layout.launcher.contains(x, y) {
                return Hit::Launcher;
            }
            if layout.clock.is_some_and(|clock| clock.contains(x, y)) {
                return Hit::Clock;
            }
            if layout.show_desktop.contains(x, y) {
                return Hit::ShowDesktop;
            }
            if let Some(&(index, _)) = layout.pinned.iter().find(|(_, icon)| icon.contains(x, y)) {
                return Hit::Pinned(index);
            }
            return layout
                .pills
                .iter()
                .find(|(_, pill)| pill.contains(x, y))
                .map_or(Hit::Taskbar, |&(id, _)| Hit::Pill(id));
        }
        let windows: Vec<&Window> = self.visible_windows().collect();
        for window in windows.into_iter().rev() {
            if let Some(part) = self.window_part(window, x, y) {
                if part == Part::Client {
                    let client = self.drawn_client_rect(window);
                    if !client_hit(window.id, x - client.x(), y - client.y()) {
                        continue;
                    }
                } else if matches!(part, Part::Resize(_)) && !window.decorated {
                    let client = self.drawn_client_rect(window);
                    let cx = (x - client.x()).clamp(0, client.width().saturating_sub(1));
                    let cy = (y - client.y()).clamp(0, client.height().saturating_sub(1));
                    if !client_hit(window.id, cx, cy) {
                        continue;
                    }
                }
                return Hit::Window(window.id, part);
            }
        }
        self.desktop_item_at(x, y)
            .map_or(Hit::Desktop, Hit::DesktopIcon)
    }

    fn window_part(&self, window: &Window, x: i32, y: i32) -> Option<Part> {
        let rect = self.frame_rect(window);
        if self.is_borderless() {
            return rect.contains(x, y).then_some(Part::Client);
        }
        if window.placement == Placement::Normal
            && !window.is_panel()
            && window.is_resizable()
            && rect.outset(RESIZE_OUTSIDE).contains(x, y)
            && let Some(edges) = resize_edges(rect, x, y)
        {
            return Some(Part::Resize(edges));
        }
        if !rect.contains(x, y) {
            return None;
        }
        if y >= rect.y() + window.titlebar_height() {
            return Some(Part::Client);
        }
        let button = self
            .window_title_buttons(window, rect)
            .into_iter()
            .find(|(_, area)| area.contains(x, y));
        Some(button.map_or(Part::Titlebar, |(button, _)| Part::Button(button)))
    }

    /// Lights what the pointer is over, `hit`, and sets the cursor for it;
    /// nothing beneath the Properties card, which is modal.
    fn update_hover(&mut self, hit: Hit) {
        // A region screenshot keeps its crosshair and lights nothing.
        if self.region.is_some() {
            return;
        }
        let modal = self.desktop_properties().is_some();
        let hover = match hit {
            _ if modal => None,
            Hit::Launcher => Some(Hover::Launcher),
            Hit::Pill(id) => Some(Hover::Pill(id)),
            Hit::Pinned(index) => Some(Hover::Pinned(index)),
            Hit::Clock => Some(Hover::Clock),
            Hit::ShowDesktop => Some(Hover::ShowDesktop),
            Hit::Window(id, Part::Button(button)) => Some(Hover::Button(id, button)),
            Hit::DesktopIcon(index) => Some(Hover::DesktopIcon(index)),
            _ => None,
        };
        self.cursor = if modal {
            DEFAULT_CURSOR
        } else {
            self.cursor_over(hit)
        };
        if hover != self.hover {
            for old_or_new in [self.hover, hover].into_iter().flatten() {
                if let Some(rect) = self.hover_rect(old_or_new) {
                    self.damage.add(rect);
                }
            }
            self.hover = hover;
        }
    }

    /// The cursor over `hit`, at the pointer: a resize edge's arrows, a
    /// hand over what a click acts on, and a text beam over what is typed
    /// into.
    fn cursor_over(&self, hit: Hit) -> &'static str {
        let (x, y) = self.pointer;
        let in_layout = |part: fn(&LauncherMenuLayout, i32, i32) -> bool| {
            self.launcher_menu_layout()
                .is_some_and(|layout| part(&layout, x, y))
        };
        match hit {
            Hit::Window(_, Part::Resize(edges)) => edges.cursor(),
            Hit::Launcher
            | Hit::Pill(_)
            | Hit::Pinned(_)
            | Hit::Clock
            | Hit::ShowDesktop
            | Hit::TaskPreview(Some(_))
            | Hit::Switcher(Some(_))
            | Hit::Window(_, Part::Button(_)) => POINTER_CURSOR,
            Hit::ControlCenter if self.control_center_part_at(x, y).is_some() => POINTER_CURSOR,
            Hit::Menu if in_layout(|layout, x, y| layout.search.contains(x, y)) => TEXT_CURSOR,
            Hit::Menu if in_layout(|layout, x, y| layout.item_at(x, y).is_some()) => POINTER_CURSOR,
            Hit::ContextMenu if self.context_menu_item_at(x, y) => POINTER_CURSOR,
            Hit::DesktopIcon(index)
                if self.desktop_rename().is_some_and(|(renamed, field, _)| {
                    renamed == index && field.contains(x, y)
                }) =>
            {
                TEXT_CURSOR
            }
            _ => DEFAULT_CURSOR,
        }
    }

    fn hover_rect(&self, hover: Hover) -> Option<Rect> {
        match hover {
            Hover::Launcher => self.taskbar_layout().map(|layout| layout.launcher),
            Hover::Clock => self.taskbar_layout()?.clock,
            Hover::ShowDesktop => self.taskbar_layout().map(|layout| layout.show_desktop),
            Hover::Pill(_) | Hover::Pinned(_) => self.taskbar_layout()?.task(hover.task()?),
            Hover::Button(id, button) => self.button_rect(id, button),
            Hover::DesktopIcon(index) => self.desktop_tile(index),
        }
    }

    fn button_rect(&self, id: WindowId, button: TitleButton) -> Option<Rect> {
        let window = self.window(id)?;
        self.window_title_buttons(window, window.rect)
            .into_iter()
            .find(|&(kind, _)| kind == button)
            .map(|(_, rect)| rect)
    }

    fn damage_button(&mut self, id: WindowId, button: TitleButton) {
        if let Some(rect) = self.button_rect(id, button) {
            self.damage.add(rect);
        }
    }

    fn press_button(&mut self, id: WindowId, button: TitleButton) -> Option<ShellAction> {
        match button {
            TitleButton::Minimize => {
                self.minimize(id);
                None
            }
            TitleButton::Maximize => {
                self.toggle_maximize(id);
                None
            }
            TitleButton::Close => Some(ShellAction::Close(id)),
        }
    }

    // ---- The Start menu --------------------------------------------------

    /// Opens the Start menu, empty and at its first app, or closes it.
    fn toggle_launcher_menu(&mut self) {
        if self.launcher_menu.is_some() {
            self.close_launcher_menu();
        } else {
            self.open_launcher_menu();
        }
    }

    /// Opens the Start menu, and closes the `Alt+Tab` switcher: only one
    /// of them is ever open.
    fn open_launcher_menu(&mut self) {
        self.dismiss_switcher();
        self.close_control_center();
        self.close_task_preview();
        // One fading out gives way, and the new one rises from where it
        // had faded to.
        self.damage_menu_card();
        self.closing_menu = None;
        self.launcher_menu = Some(LauncherMenu::default());
        self.find_matches();
        self.damage_menu_card();
        self.damage_launcher();
    }

    /// Closes the Start menu: at once for everything but drawing, which
    /// fades it out from the next tick, if it had risen at all.
    fn close_launcher_menu(&mut self) {
        self.let_go_of_tile();
        if self.launcher_menu.is_some() {
            self.damage_menu_card();
            let layout = self.launcher_menu_layout();
            let menu = self.launcher_menu.take();
            self.closing_menu = menu
                .zip(layout)
                .filter(|_| self.menu_rise.is_shown(self.now));
            self.damage_launcher();
        }
    }

    /// Finds the apps matching the open Start menu's search again, the
    /// best matches first and ties in the menu's order.
    fn find_matches(&mut self) {
        let Some(menu) = &mut self.launcher_menu else {
            return;
        };
        let query = menu.query.to_lowercase();
        let mut ranked: Vec<(u8, usize)> = self
            .app_keys
            .iter()
            .enumerate()
            .filter_map(|(app, key)| Some((key.rank(&query)?, app)))
            .collect();
        ranked.sort_by_key(|&(rank, _)| rank);
        menu.matches.clear();
        menu.matches.extend(ranked.into_iter().map(|(_, app)| app));
    }

    /// Keeps the highlighted app among the matches and shown, and the body
    /// scrolled no further than its last row.
    fn keep_selection_listed(&mut self) {
        let Some(layout) = self.launcher_menu_layout() else {
            return;
        };
        let (columns, rows) = (layout.columns(), layout.rows());
        let Some(menu) = &mut self.launcher_menu else {
            return;
        };
        let matches = menu.matches.len();
        menu.selected = menu.selected.filter(|&index| index < matches);
        menu.hovered = menu.hovered.filter(|&index| index < matches);
        if let Some(selected) = menu.selected {
            let row = selected / columns;
            let first = (menu.first / columns)
                .min(row)
                .max((row + 1).saturating_sub(rows));
            menu.first = first * columns;
        }
        menu.first = menu.first.min(layout.last_first(matches));
    }

    /// Redraws the Start menu's card and shadow, open or fading out.
    fn damage_menu_card(&mut self) {
        if let Some((_, layout)) = self.drawn_launcher_menu() {
            self.damage_card(layout.card);
        }
    }

    /// Redraws a Start menu `card` and its shadow, wherever it is on its
    /// way up, which reaches onto the taskbar: with the whole bar when it
    /// touches it, as a damage edge across the launcher's and buttons'
    /// rounded corners would draw them a shade off.
    pub(super) fn damage_card(&mut self, card: Rect) {
        let area = rise_area(card, POPOVER_SHADOW, self.popovers_from_above());
        self.popup_damage.add(area);
        if let Some(bar) = self.taskbar_bar()
            && area.intersect(bar).is_some()
        {
            self.popup_damage.add(bar);
        }
    }

    /// Redraws the launcher, whose look follows the Start menu.
    fn damage_launcher(&mut self) {
        if let Some(launcher) = self.launcher_rect() {
            self.damage.add(launcher);
        }
    }

    /// Redraws the open Start menu's `index`th match.
    fn damage_menu_item(&mut self, index: usize) {
        if let Some(item) = self
            .launcher_menu_layout()
            .and_then(|layout| layout.item(index))
        {
            self.popup_damage.add(item);
        }
    }

    fn hover_menu_row(&mut self, x: i32, y: i32) {
        let Some(layout) = self.launcher_menu_layout() else {
            return;
        };
        let hovered = layout.item_at(x, y);
        let Some(menu) = &mut self.launcher_menu else {
            return;
        };
        if menu.hovered == hovered {
            return;
        }
        let old = std::mem::replace(&mut menu.hovered, hovered);
        for index in [old, hovered].into_iter().flatten() {
            if let Some(item) = layout.item(index) {
                self.popup_damage.add(item);
            }
        }
    }

    /// A press on the open Start menu: an app starts with the primary
    /// button, and the secondary opens its context menu; anywhere else on
    /// it, nothing happens, and nothing behind it gets the press.
    fn press_menu(&mut self, x: i32, y: i32, button: MouseButton) -> Option<ShellAction> {
        let index = self.launcher_menu_layout()?.item_at(x, y)?;
        match button {
            MouseButton::Left => {
                self.drag = Some(Drag::Tile {
                    index,
                    start: (x, y),
                });
                self.damage_menu_item(index);
                None
            }
            MouseButton::Right => {
                let app = self.launcher_match(index)?.clone();
                self.open_app_menu((x, y), app);
                None
            }
            MouseButton::Middle => None,
        }
    }

    /// Closes the Start menu and starts its `index`th match.
    fn launch_match(&mut self, index: usize) -> Option<ShellAction> {
        let app = self.launcher_match(index)?.clone();
        self.close_launcher_menu();
        Some(ShellAction::LaunchApp(app))
    }

    /// Highlights the `next` match: redraws the two items that changed, or
    /// the body when it scrolls.
    fn select_match(&mut self, next: usize) {
        let Some(layout) = self.launcher_menu_layout() else {
            return;
        };
        let Some(menu) = &mut self.launcher_menu else {
            return;
        };
        if menu.selected == Some(next) {
            return;
        }
        let old = menu.selected.replace(next);
        let first = menu.first;
        self.keep_selection_listed();
        if self.launcher_menu.as_ref().map(|menu| menu.first) == Some(first) {
            for index in [old, Some(next)].into_iter().flatten() {
                if let Some(item) = layout.item(index) {
                    self.popup_damage.add(item);
                }
            }
        } else {
            self.popup_damage.add(layout.body);
        }
    }

    /// Moves the highlight for an arrow key or `Tab`: in the grid, by a
    /// tile left and right and by a row up and down; in the results, by
    /// one up and down. It stops at the ends; with nothing highlighted, it
    /// starts at the first match.
    fn move_selection(&mut self, code: &str) {
        let Some(menu) = &self.launcher_menu else {
            return;
        };
        let grid = menu.query.is_empty();
        let row = if grid { MENU_COLUMNS } else { 1 };
        let row = isize::try_from(row).unwrap_or(1);
        let step = match code {
            "ArrowLeft" | "ArrowRight" if !grid => return,
            "ArrowLeft" => -1,
            "ArrowRight" => 1,
            "ArrowUp" => -row,
            "ArrowDown" => row,
            _ if self.modifiers.shift.held() => -1,
            _ => 1,
        };
        let matches = menu.matches.len();
        if matches == 0 {
            return;
        }
        let next = menu.selected.map_or(0, |selected| {
            selected
                .checked_add_signed(step)
                .filter(|&next| next < matches)
                .unwrap_or(selected)
        });
        self.select_match(next);
    }

    /// Scrolls the Start menu's body a row down or up, as far as it goes.
    fn scroll_menu(&mut self, down: bool) {
        let Some(layout) = self.launcher_menu_layout() else {
            return;
        };
        let Some(menu) = &mut self.launcher_menu else {
            return;
        };
        let columns = layout.columns();
        let first = if down {
            (menu.first + columns).min(layout.last_first(menu.matches.len()))
        } else {
            menu.first.saturating_sub(columns)
        };
        if first == menu.first {
            return;
        }
        menu.first = first;
        menu.hovered = None;
        self.popup_damage.add(layout.body);
        let (x, y) = self.pointer;
        self.hover_menu_row(x, y);
    }

    /// A key pressed while the Start menu is open: it moves the highlight,
    /// starts the highlighted app, closes the menu or edits the search.
    fn menu_key(&mut self, code: &str, keysym: u32) -> Option<ShellAction> {
        match code {
            "Escape" => self.close_launcher_menu(),
            "Enter" | "NumpadEnter" => {
                let selected = self.launcher_menu.as_ref()?.selected?;
                return self.launch_match(selected);
            }
            "ArrowLeft" | "ArrowRight" | "ArrowUp" | "ArrowDown" | "Tab" => {
                self.move_selection(code);
            }
            "Backspace" => self.edit_query(|query| query.pop().is_some()),
            _ => {
                let modifiers = self.modifiers;
                let chord = modifiers.ctrl.held() || modifiers.alt.held() || modifiers.logo.held();
                if !chord && let Some(typed) = typed_char(keysym, code, modifiers.shift.held()) {
                    self.edit_query(|query| {
                        let room = query.chars().count() < MAX_QUERY_CHARS;
                        if room {
                            query.push(typed);
                        }
                        room
                    });
                }
            }
        }
        None
    }

    /// Changes the Start menu's search when `edit` says it changed: the
    /// best match is highlighted, or nothing once the search is empty
    /// again. The card stays as large, and is redrawn without its shadow.
    fn edit_query(&mut self, edit: impl FnOnce(&mut String) -> bool) {
        let Some(menu) = &mut self.launcher_menu else {
            return;
        };
        if !edit(&mut menu.query) {
            return;
        }
        menu.first = 0;
        menu.hovered = None;
        // The app held may be gone from the matches, or moved.
        self.let_go_of_tile();
        self.find_matches();
        let Some(menu) = &mut self.launcher_menu else {
            return;
        };
        menu.selected = (!menu.query.is_empty() && !menu.matches.is_empty()).then_some(0);
        if let Some(layout) = self.launcher_menu_layout() {
            self.popup_damage.add(layout.card);
        }
    }

    /// Lets go of a Start menu app held, which then doesn't start.
    fn let_go_of_tile(&mut self) {
        if let Some(Drag::Tile { index, .. }) = self.drag {
            self.damage_menu_item(index);
            self.drag = None;
        }
    }

    /// Redraws the taskbar button or Start menu app held.
    fn damage_held(&mut self) {
        match self.drag {
            Some(Drag::Pill { .. } | Drag::PinnedApp { .. }) => self.damage_taskbar(),
            Some(Drag::Tile { index, .. }) => self.damage_menu_item(index),
            Some(Drag::Control(_)) => self.damage_control_center(),
            _ => {}
        }
    }

    /// The pointer pressing a taskbar button moved to `x`: once it has
    /// travelled far enough sideways, the button follows it, trading
    /// places with each neighbor whose middle its own middle passes.
    fn drag_pill(&mut self, x: i32) {
        let Some(Drag::Pill {
            id,
            start_x,
            grab_x,
            dragging,
            ..
        }) = self.drag
        else {
            return;
        };
        let dragging = dragging || (x - start_x).abs() >= DRAG_THRESHOLD;
        self.drag = Some(Drag::Pill {
            id,
            start_x,
            grab_x,
            current_x: x,
            dragging,
        });
        if !dragging {
            return;
        }
        self.cursor = GRABBING_CURSOR;
        // It follows the pointer from where it is now. Where it trades
        // places goes by the pointer, unlike where it is drawn, which
        // stops at the track's ends.
        self.task_glides
            .retain(|glide| glide.task != Task::Windows(id));
        while let Some(layout) = self.taskbar_layout()
            && let Some(index) = layout.pills.iter().position(|&(pill, _)| pill == id)
        {
            let middle = |rect: Rect| rect.x() + rect.width() / 2;
            let center = x - grab_x + layout.pills[index].1.width() / 2;
            let neighbor = if index > 0 && center < middle(layout.pills[index - 1].1) {
                index - 1
            } else if layout
                .pills
                .get(index + 1)
                .is_some_and(|&(_, next)| center > middle(next))
            {
                index + 1
            } else {
                break;
            };
            let (other, was) = layout.pills[neighbor];
            if !self.swap_tasks(id, other) {
                break;
            }
            // The neighbor glides from where it was drawn to its new place.
            self.glide_passed(Task::Windows(other), was);
        }
        self.damage_taskbar();
    }

    fn drag_move(&mut self, x: i32, y: i32) {
        let Some(Drag::Move {
            id,
            mut grab,
            start,
            moved,
        }) = self.drag
        else {
            return;
        };
        let past_threshold =
            (x - start.0).abs() > DRAG_THRESHOLD || (y - start.1).abs() > DRAG_THRESHOLD;
        if !moved && !past_threshold {
            return;
        }
        // A drag, not the first click of a double click.
        self.last_click = None;
        self.cursor = GRABBING_CURSOR;
        let Some(index) = self.index(id) else {
            return;
        };
        let window = &self.windows[index];
        if window.placement != Placement::Normal {
            // Tear a maximized or snapped window off: it takes back its
            // floating size, with the pointer at the same share of the
            // titlebar's width as before.
            let (rect, normal) = (window.rect, window.normal);
            let scaled = i64::from(grab.0) * i64::from(normal.width()) / i64::from(rect.width());
            grab.0 = between(i32::try_from(scaled).unwrap_or(0), 0, normal.width() - 1);
            self.set_rect(index, normal, Placement::Normal);
        }
        self.drag = Some(Drag::Move {
            id,
            grab,
            start,
            moved: true,
        });

        let work = self.work_area();
        let window = &self.windows[index];
        let width = window.rect.width();
        let rect = Rect::new_clamped(
            between(
                x - grab.0,
                work.x() - width + KEEP_VISIBLE,
                work.right() - KEEP_VISIBLE,
            ),
            between(y - grab.1, work.y(), work.bottom() - TITLEBAR_HEIGHT),
            width,
            window.rect.height(),
        );
        self.set_rect(index, rect, Placement::Normal);

        let preview = if x < work.x() + SNAP_EDGE {
            Some(self.placement_rect(Placement::SnappedLeft, rect))
        } else if x >= work.right() - SNAP_EDGE {
            Some(self.placement_rect(Placement::SnappedRight, rect))
        } else if y < work.y() + SNAP_EDGE {
            Some(work)
        } else {
            None
        }
        .filter(|target| self.windows[index].allows_size(target.width(), target.height(), work));
        self.set_snap_preview(preview);
    }

    fn drag_resize(&mut self, id: WindowId, edges: ResizeEdges, from: Rect, delta: (i32, i32)) {
        let Some(index) = self.index(id) else {
            return;
        };
        let work = self.work_area();
        let window = &self.windows[index];
        if !window.is_resizable() {
            return;
        }
        // Cap effective minimums against the work area / current frame so a
        // huge client `min_size` cannot explode the frame or overflow `i32`.
        let min_width = window.min_width().min(work.width().max(from.width()));
        let min_height = window.min_height().min(work.height().max(from.height()));
        let max_width = window.max_width().map(|max| max.max(min_width));
        let max_height = window.max_height().map(|max| max.max(min_height));
        let (mut left, mut top, mut right, mut bottom) =
            (from.x(), from.y(), from.right(), from.bottom());
        match edges.horizontal {
            Some(Horizontal::Left) => {
                let min_left = max_width.map_or(i32::MIN, |max| right.saturating_sub(max));
                left = between(
                    left.saturating_add(delta.0),
                    min_left,
                    right.saturating_sub(min_width),
                );
            }
            Some(Horizontal::Right) => {
                let max_right = max_width.map_or(i32::MAX, |max| left.saturating_add(max));
                right = between(
                    right.saturating_add(delta.0),
                    left.saturating_add(min_width),
                    max_right,
                );
            }
            None => {}
        }
        match edges.vertical {
            Some(Vertical::Top) => {
                let min_top = max_height
                    .map_or(work.y(), |max| bottom.saturating_sub(max))
                    .max(work.y());
                top = between(
                    top.saturating_add(delta.1),
                    min_top,
                    bottom.saturating_sub(min_height),
                );
            }
            Some(Vertical::Bottom) => {
                let max_bottom = max_height.map_or(i32::MAX, |max| top.saturating_add(max));
                bottom = between(
                    bottom.saturating_add(delta.1),
                    top.saturating_add(min_height),
                    max_bottom,
                );
            }
            None => {}
        }
        let rect = Rect::new_clamped(
            left,
            top,
            right.saturating_sub(left),
            bottom.saturating_sub(top),
        );
        self.set_rect(index, rect, Placement::Normal);
    }

    /// Ends a drag of `id`, which is going away from under the pointer.
    fn cancel_drag_of(&mut self, id: WindowId) {
        if self
            .drag
            .as_ref()
            .is_some_and(|drag| drag.window() == Some(id))
        {
            self.drag = None;
            self.set_snap_preview(None);
        }
    }

    /// Shows `text` in a toast at the foot of the screen from `now`, in
    /// place of any toast showing: it fades in, shows for a moment and
    /// fades out by itself.
    pub fn show_toast(&mut self, kind: ToastKind, text: impl Into<String>, now: Instant) {
        self.toast = Some(Toast {
            kind,
            text: label(text),
            shown_at: now,
        });
        if let Some(area) = self.toast_area() {
            self.damage.add(area);
        }
    }

    /// What the tooltip of `hover` says, for what has one: a pinned app's
    /// name while none of its windows is open, whose preview shows them
    /// otherwise, the full date, and what `Show desktop` does.
    fn tooltip_text(&self, hover: Hover) -> Option<&str> {
        let text = match hover {
            Hover::Pinned(index) if self.task_windows(Task::Pinned(index)).is_empty() => {
                &self.pinned_app(index)?.name
            }
            Hover::Clock => &self.date,
            Hover::ShowDesktop => "Show desktop",
            Hover::Pill(_)
            | Hover::Pinned(_)
            | Hover::Button(..)
            | Hover::Launcher
            | Hover::DesktopIcon(_) => return None,
        };
        (!text.is_empty()).then_some(text)
    }

    /// What the pointer rests on that has a tooltip, unless it drags or
    /// the Properties card shows.
    fn tooltip_target(&self) -> Option<Hover> {
        self.hover.filter(|&hover| {
            self.drag.is_none()
                && !self.control_center.is_open()
                && !self.task_preview.is_open()
                && self.desktop_properties().is_none()
                && self.tooltip_text(hover).is_some()
        })
    }

    /// Puts the tooltip away once what it is for is no longer under the
    /// pointer, such as a window that closed, and redraws where it shows
    /// whenever it shows, moves, says something else or goes away.
    fn sync_tooltip(&mut self) {
        if self.tooltip.target().is_some() && self.tooltip.target() != self.tooltip_target() {
            self.tooltip.hover(None, self.now);
        }
        let shown = self
            .tooltip_area()
            .zip(self.tooltip().map(|(text, _)| text));
        let drawn = self
            .drawn_tooltip
            .as_ref()
            .map(|(area, text)| (*area, text.as_str()));
        if shown == drawn {
            return;
        }
        let shown = shown.map(|(area, text)| (area, text.to_owned()));
        for (area, _) in self.drawn_tooltip.iter().chain(&shown) {
            self.damage.add(*area);
        }
        self.drawn_tooltip = shown;
    }

    /// Clears the hover highlight and the cursor.
    fn clear_hover(&mut self) {
        if let Some(rect) = self.hover.and_then(|hover| self.hover_rect(hover)) {
            self.damage.add(rect);
        }
        self.hover = None;
        self.cursor = DEFAULT_CURSOR;
    }

    fn set_snap_preview(&mut self, preview: Option<Rect>) {
        if preview != self.snap_preview {
            for rect in [self.snap_drawn, preview].into_iter().flatten() {
                self.damage.add(rect);
            }
            self.snap_preview = preview;
            // A preview going away fades out where it was.
            if preview.is_some() {
                self.snap_drawn = preview;
            }
        }
    }

    /// The placement whose rectangle a snap preview shows.
    fn snap_placement(&self, target: Rect) -> Placement {
        let work = self.work_area();
        if target == work {
            Placement::Maximized
        } else if target.x() == work.x() {
            Placement::SnappedLeft
        } else {
            Placement::SnappedRight
        }
    }

    fn toggle_maximize(&mut self, id: WindowId) {
        let placement = match self.window(id).map(|window| window.placement) {
            Some(Placement::Normal) => Placement::Maximized,
            Some(_) => Placement::Normal,
            None => return,
        };
        self.place(id, placement);
    }

    fn logo_arrow(&mut self, id: WindowId, code: &str) {
        let Some(current) = self
            .window(id)
            .filter(|window| !window.is_panel())
            .map(|window| window.placement)
        else {
            return;
        };
        let next = match (code, current) {
            ("ArrowLeft", Placement::SnappedRight) | ("ArrowRight", Placement::SnappedLeft) => {
                Placement::Normal
            }
            ("ArrowLeft", _) => Placement::SnappedLeft,
            ("ArrowRight", _) => Placement::SnappedRight,
            ("ArrowUp", _) => Placement::Maximized,
            ("ArrowDown", Placement::Normal) => {
                self.minimize(id);
                return;
            }
            _ => Placement::Normal,
        };
        self.place(id, next);
    }

    /// Moves a window to `placement`, remembering its floating frame: its
    /// frame glides there from where it is drawn, from the next tick. The
    /// Quick Look panel stays centered where it floats.
    fn place(&mut self, id: WindowId, placement: Placement) {
        let Some(index) = self
            .index(id)
            .filter(|&index| !self.windows[index].is_panel())
        else {
            return;
        };
        let rect = self.placement_rect(placement, self.windows[index].normal);
        let work = self.work_area();
        if placement != Placement::Normal
            && !self.is_borderless()
            && !self.windows[index].allows_size(rect.width(), rect.height(), work)
        {
            return;
        }
        let drawn = self.frame_rect(&self.windows[index]);
        let bounds = self.windows[index].bounds;
        let glides = !self.is_borderless();
        let window = &mut self.windows[index];
        if window.placement == Placement::Normal {
            window.normal = window.rect;
        }
        if placement == Placement::Fullscreen && window.placement != Placement::Fullscreen {
            window.unfullscreen = window.placement;
        }
        self.set_rect(index, rect, placement);
        let window = &mut self.windows[index];
        if glides && !window.minimized && drawn != rect {
            // One already gliding carries on from where it is drawn.
            window.bounds = Some(bounds.unwrap_or_else(|| RectTween::settled(drawn)));
        }
    }

    fn placement_rect(&self, placement: Placement, normal: Rect) -> Rect {
        if self.is_borderless() {
            return Rect::new_clamped(0, 0, self.width, self.height);
        }
        let work = self.work_area();
        let half = work.width() / 2;
        match placement {
            Placement::Normal => normal,
            Placement::Maximized => work,
            Placement::Fullscreen => Rect::new_clamped(0, 0, self.width, self.height),
            Placement::SnappedLeft => Rect::new_clamped(work.x(), work.y(), half, work.height()),
            Placement::SnappedRight => Rect::new_clamped(
                work.x() + half,
                work.y(),
                work.width() - half,
                work.height(),
            ),
        }
    }

    /// Sets a window's frame and placement at once, damaging both frames.
    fn set_rect(&mut self, index: usize, rect: Rect, placement: Placement) {
        let window = &mut self.windows[index];
        let old = window.rect;
        if let Some(bounds) = window.bounds.take() {
            self.damage_frame(bounds.extent());
        }
        let window = &mut self.windows[index];
        window.rect = rect;
        window.placement = placement;
        if placement == Placement::Normal {
            window.normal = rect;
        }
        if old != rect && !window.minimized {
            self.damage_frame(old);
            self.damage_frame(rect);
        }
    }

    /// Minimizes a window to the taskbar; never the Quick Look panel,
    /// which has no button there to come back from.
    fn minimize(&mut self, id: WindowId) {
        let Some(index) = self
            .index(id)
            .filter(|&index| !self.windows[index].is_panel())
        else {
            return;
        };
        self.cancel_drag_of(id);
        if matches!(self.hover, Some(Hover::Button(hovered, _)) if hovered == id) {
            self.clear_hover();
        }
        let mut window = self.windows.remove(index);
        window.minimized = true;
        window.opening = false;
        let rect = window.rect;
        // Minimized windows go to the back, so `Alt+Tab` lists them last.
        self.windows.insert(0, window);
        self.damage_frame(rect);
        self.damage_focus_and_taskbar();
    }

    /// Restores, focuses and raises a window: the windows `Show desktop`
    /// minimized stay so.
    fn raise(&mut self, id: WindowId) {
        let Some(index) = self.index(id) else {
            return;
        };
        self.shown_desktop = None;
        let was_focused = self.focused();
        self.leave_desktop();
        self.focus_panel(Some(id));
        if was_focused == Some(id) && index + 1 == self.windows.len() {
            return;
        }
        let mut window = self.windows.remove(index);
        window.minimized = false;
        let rect = window.rect;
        self.stack(window);
        self.damage_frame(rect);
        if let Some(previous) = was_focused.and_then(|previous| self.window(previous)) {
            let previous = previous.rect;
            self.damage_frame(previous);
        }
        self.damage_focus_and_taskbar();
    }

    /// Closes the `Alt+Tab` switcher, which fades out from the next tick;
    /// returns the window it had highlighted.
    fn dismiss_switcher(&mut self) -> Option<WindowId> {
        let switcher = self.switcher.take()?;
        let selected = switcher.order.get(switcher.selected).copied();
        self.closing_switcher = Some(switcher);
        self.damage_switcher();
        selected
    }

    /// `Alt+Tab`, or `Alt+Shift+Tab` back: opens the switcher on the
    /// window used before the focused one, or moves its highlight on.
    fn cycle_switcher(&mut self) {
        let backwards = self.modifiers.shift.held();
        if self.switcher.is_none() {
            let order: Vec<WindowId> = self
                .windows
                .iter()
                .rev()
                .filter(|window| !window.is_panel())
                .map(|window| window.id)
                .collect();
            if order.is_empty() {
                return;
            }
            self.close_control_center();
            self.close_task_preview();
            // Opening already takes the first step away from the focused
            // window; one still fading out gives way. From Quick Look,
            // which has no tile, the first step on is to the window under
            // it.
            let from_panel = self
                .focused()
                .and_then(|id| self.window(id))
                .is_some_and(Window::is_panel);
            let selected = if from_panel && !backwards {
                order.len() - 1
            } else {
                0
            };
            self.damage_switcher();
            self.closing_switcher = None;
            self.switcher = Some(Switcher { order, selected });
        }
        self.step_switcher(backwards);
    }

    /// Moves the open switcher's highlight a tile on, or `back`, round
    /// from the last to the first, redrawing only the switcher.
    fn step_switcher(&mut self, back: bool) {
        let Some(switcher) = &mut self.switcher else {
            return;
        };
        let count = switcher.order.len().max(1);
        switcher.selected = if back {
            (switcher.selected + count - 1) % count
        } else {
            (switcher.selected + 1) % count
        };
        self.damage_switcher();
    }

    /// Refits windows to the screen, chrome and taskbar after a change,
    /// damaging the old and new frames of each window that moved.
    fn relayout(&mut self) {
        let work = self.work_area();
        let borderless = self.is_borderless();
        for index in 0..self.windows.len() {
            let window = &self.windows[index];
            let (placement, rect) = match window.placement {
                _ if window.is_panel() => (Placement::Normal, self.panel_rect()),
                Placement::Normal if !borderless => (
                    Placement::Normal,
                    window.clamp_normal(window.normal, work, false),
                ),
                placement => {
                    let target = self.placement_rect(placement, window.normal);
                    if !borderless && !window.allows_size(target.width(), target.height(), work) {
                        (
                            Placement::Normal,
                            window.clamp_normal(window.normal, work, false),
                        )
                    } else {
                        (placement, target)
                    }
                }
            };
            let window = &mut self.windows[index];
            window.placement = placement;
            let old = std::mem::replace(&mut window.rect, rect);
            if let Some(bounds) = window.bounds.take() {
                self.damage.add(bounds.extent().outset(SHADOW_EXTENT));
            }
            let window = &mut self.windows[index];
            if window.placement == Placement::Normal && !borderless {
                window.normal = rect;
            } else if !borderless {
                window.normal = window.clamp_normal(window.normal, work, false);
            }
            if old != rect && !window.minimized {
                self.damage_frame(old);
                self.damage_frame(rect);
            }
        }
        // The work area's height sets how many icons a column holds.
        self.layout_desktop();
    }

    fn index(&self, id: WindowId) -> Option<usize> {
        self.windows.iter().position(|window| window.id == id)
    }

    /// Whether nothing of a window's app shows, its pixels drawn at
    /// `scale`: it is minimized, or a window shown over it, at rest, whose
    /// opaque app reaches across all of its client area, square of its
    /// rounded corners.
    #[must_use]
    pub fn is_hidden(&self, id: WindowId, scale: i32) -> bool {
        let Some(index) = self.index(id) else {
            return false;
        };
        let window = &self.windows[index];
        if window.minimized {
            return true;
        }
        let client = self.drawn_client_rect(window);
        let shown: Vec<WindowId> = self.visible_windows().map(Window::id).collect();
        self.windows[index + 1..]
            .iter()
            .filter(|above| shown.contains(&above.id))
            .filter_map(|above| self.opaque_client(above, scale))
            .any(|solid| solid.intersect(client) == Some(client))
    }

    /// Where a window's app is drawn opaque, when it is at rest, not a
    /// panel, and its app's pixels, at `scale`, are all opaque: what of
    /// its client area its pixels reach, square of rounded corners.
    fn opaque_client(&self, window: &Window, scale: i32) -> Option<Rect> {
        if !window.is_opaque() || window.is_panel() || !self.window_motion(window).is_rest() {
            return None;
        }
        let buffer = window.buffer.as_ref()?;
        let client = self.drawn_client_rect(window);
        let corner = if !self.is_borderless() && window.placement == Placement::Normal {
            i32::from(self.style.radius)
        } else {
            0
        };
        let side = |pixels: u32| i32::try_from(pixels).unwrap_or(i32::MAX) / scale.max(1);
        let shown = Rect::new(
            client.x(),
            client.y(),
            side(buffer.width()),
            side(buffer.height()),
        )?
        .intersect(client)?;
        Rect::new(
            shown.x(),
            shown.y() + corner,
            shown.width(),
            shown.height() - 2 * corner,
        )
    }

    /// Puts `window` on top of the others, and under the Quick Look panel
    /// unless it is it: the panel floats over every window.
    fn stack(&mut self, window: Window) {
        let top = if window.is_panel() {
            self.windows.len()
        } else {
            self.windows
                .iter()
                .position(Window::is_panel)
                .unwrap_or(self.windows.len())
        };
        self.windows.insert(top, window);
    }

    /// Where the Quick Look panel floats: its size, within the work area,
    /// centered in it.
    fn panel_rect(&self) -> Rect {
        let work = self.work_area();
        let (width, height) = crate::preview_app::WINDOW_SIZE;
        let width = i32::try_from(width).unwrap_or(i32::MAX).min(work.width());
        let height = i32::try_from(height).unwrap_or(i32::MAX).min(work.height());
        Rect::new_clamped(
            work.x() + (work.width() - width) / 2,
            work.y() + (work.height() - height) / 2,
            width,
            height,
        )
    }

    /// Makes a window the Quick Look panel: frameless, centered over the
    /// windows, its button gone from the taskbar, with the focus. Only one
    /// is ever open: one already open is closed.
    fn make_panel(&mut self, id: WindowId) {
        let open: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|window| window.is_panel())
            .map(Window::id)
            .collect();
        for other in open {
            self.defer_action(Some(ShellAction::Close(other)));
        }
        let Some(index) = self.index(id) else {
            return;
        };
        let taskbar = self.taskbar_layout();
        let previewed = self.preview_before();
        self.leave_desktop();
        let mut window = self.windows.remove(index);
        let old = window.rect;
        let rect = self.panel_rect();
        window.layer = Layer::Panel { focused: true };
        window.placement = Placement::Normal;
        window.rect = rect;
        window.normal = rect;
        window.bounds = None;
        let minimized = window.minimized;
        self.windows.push(window);
        self.taskbar_order.retain(|&other| other != id);
        self.task_glides
            .retain(|glide| glide.task != Task::Windows(id));
        if matches!(self.hover, Some(Hover::Pill(_) | Hover::Button(..))) {
            self.clear_hover();
        }
        if !minimized {
            self.damage_frame(old);
            self.damage_frame(rect);
        }
        self.reflow_taskbar(taskbar, previewed);
        self.damage_focus_and_taskbar();
    }

    /// Gives the focus to the Quick Look panel `id` names, or lets the
    /// window under it have it.
    fn focus_panel(&mut self, id: Option<WindowId>) {
        for window in &mut self.windows {
            if let Layer::Panel { focused } = &mut window.layer {
                *focused = Some(window.id) == id;
            }
        }
    }

    /// Closes the Quick Look panel, as `Show desktop` does, once what
    /// asked settles: every one, as one replacing another may still be open
    /// while the other closes.
    pub(super) fn dismiss_panel(&mut self) {
        let panels: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|window| window.is_panel())
            .map(Window::id)
            .collect();
        for panel in panels {
            self.defer_action(Some(ShellAction::Close(panel)));
        }
    }

    fn damage_frame(&mut self, rect: Rect) {
        self.damage.add(rect.outset(SHADOW_EXTENT));
    }

    fn damage_taskbar(&mut self) {
        if let Some(layout) = self.taskbar_layout() {
            self.damage.add(layout.bar);
        }
    }

    fn damage_switcher(&mut self) {
        if let Some((card, _)) = self.switcher_layout() {
            self.popup_damage.add(card.outset(SHADOW_EXTENT));
        }
    }

    /// Redraws what shows the windows' pixels and titles small: the open
    /// switcher and the open preview of a taskbar button's windows.
    fn damage_window_previews(&mut self) {
        if self.switcher.is_some() {
            self.damage_switcher();
        }
        if self.task_preview.is_open() {
            self.damage_task_preview();
        }
    }

    /// After the stacking changed: the taskbar's active pill moves, and in
    /// borderless chrome a different app fills the screen.
    fn damage_focus_and_taskbar(&mut self) {
        if self.is_borderless() {
            self.damage.add_all();
        }
        if let Some(focused) = self.focused().and_then(|id| self.window(id)) {
            let rect = focused.rect;
            self.damage_frame(rect);
        } else if self.desktop_focused() {
            self.damage_desktop_selection();
        }
        self.damage_taskbar();
    }

    fn damage_all_windows_and_taskbar(&mut self) {
        let frames: Vec<Rect> = self.visible_windows().map(|window| window.rect).collect();
        for rect in frames {
            self.damage_frame(rect);
        }
        self.damage_focus_and_taskbar();
    }
}

/// The character a key press types into the Start menu's search: by its
/// XKB `keysym` (Latin-1, or Unicode above `0x0100_0000`), or, for presses
/// without one, as an agent's typing sends, by its US-layout letter, digit,
/// space or punctuation `code`.
fn typed_char(keysym: u32, code: &str, shift: bool) -> Option<char> {
    const UNICODE_KEYSYM: u32 = 0x0100_0000;
    let typed = match keysym {
        0 => crate::wayland::keys::key_char(code, shift),
        0x20..=0x7e | 0xa0..=0xff => char::from_u32(keysym),
        _ => keysym.checked_sub(UNICODE_KEYSYM).and_then(char::from_u32),
    };
    typed.filter(|typed| !typed.is_control())
}

/// Where a taskbar item `height` pixels tall sits on `bar`: centered on the
/// glass, which along a docked bar's edge facing the desktop gives up a
/// pixel each to its border and the shine under it, so items shift a pixel
/// away from that edge.
fn item_y(bar: Rect, height: i32) -> i32 {
    let nudge = match bar.y() {
        _ if BAR.margin > 0 => 0,
        0 => -1,
        _ => 1,
    };
    bar.y() + (BAR.height - height) / 2 + nudge
}

/// The `index`th taskbar button of `layout` dragged with the pointer at
/// `current_x`, `grab_x` from its left edge: along the buttons' track,
/// from the first one's left edge to the last one's right.
fn dragged_pill(layout: &TaskbarLayout, index: usize, grab_x: i32, current_x: i32) -> Option<Rect> {
    let (_, slot) = *layout.pills.get(index)?;
    let (first, last) = (layout.pills.first()?.1, layout.pills.last()?.1);
    let x = between(current_x - grab_x, first.x(), last.right() - slot.width());
    Some(Rect::new_clamped(x, slot.y(), slot.width(), slot.height()))
}

/// `value` limited to `low..=high`, where `low` wins when the range is
/// empty (a window larger than a tiny screen keeps its titlebar's top on
/// it), unlike `i32::clamp`, which panics then.
fn between(value: i32, low: i32, high: i32) -> i32 {
    value.min(high).max(low)
}

/// A title or clock text, cut to what a label shows: apps set titles, and
/// a longer one only costs memory and time.
fn label(text: impl Into<String>) -> String {
    let mut text = text.into();
    text.truncate(clip_label(&text).len());
    text
}

/// Which edges of `rect` the point grabs, if any: the outer few pixels of
/// each side, and a longer stretch near each corner.
fn resize_edges(rect: Rect, x: i32, y: i32) -> Option<ResizeEdges> {
    let near_left = x < rect.x() + RESIZE_INSIDE;
    let near_right = x >= rect.right() - RESIZE_INSIDE;
    let near_top = y < rect.y() + RESIZE_INSIDE;
    let near_bottom = y >= rect.bottom() - RESIZE_INSIDE;
    let corner_left = x < rect.x() + CORNER_GRAB;
    let corner_right = x >= rect.right() - CORNER_GRAB;
    let corner_top = y < rect.y() + CORNER_GRAB;
    let corner_bottom = y >= rect.bottom() - CORNER_GRAB;
    let on_side = near_left || near_right || near_top || near_bottom;
    if !on_side {
        return None;
    }
    let horizontal = if near_left || ((near_top || near_bottom) && corner_left) {
        Some(Horizontal::Left)
    } else if near_right || ((near_top || near_bottom) && corner_right) {
        Some(Horizontal::Right)
    } else {
        None
    };
    let vertical = if near_top || ((near_left || near_right) && corner_top) {
        Some(Vertical::Top)
    } else if near_bottom || ((near_left || near_right) && corner_bottom) {
        Some(Vertical::Bottom)
    } else {
        None
    };
    Some(ResizeEdges {
        horizontal,
        vertical,
    })
}

#[cfg(test)]
mod tests {
    use hotseat_proto::{ColorScheme, ThemeConfig, ThemePalette};

    use std::collections::BTreeMap;

    use super::popover::{POPOVER_CLOSE, POPOVER_OPEN};
    use super::*;
    use crate::shell::desktop::{DesktopLayout, MAX_PINNED_APPS};
    use crate::ui::widgets::{MENU_MARGIN, MenuEntry, TOOLTIP_DWELL};

    const WIDTH: u16 = 1280;
    const HEIGHT: u16 = 800;

    struct Desk {
        wm: WindowManager,
        now: Instant,
    }

    impl Desk {
        fn new(theme: Theme) -> Self {
            Self {
                wm: {
                    let mut wm = WindowManager::new(WIDTH, HEIGHT, theme, SeatMode::Agent);
                    wm.measure_menus_with(crate::shell::text::TextRenderer::bitmap());
                    wm
                },
                now: Instant::now(),
            }
        }

        fn input(&mut self, event: &InputEvent) -> Option<ShellAction> {
            self.now += Duration::from_millis(16);
            self.wm.handle_input(event, self.now)
        }

        fn point(x: i32, y: i32) -> (u16, u16) {
            (
                u16::try_from(x).expect("on screen"),
                u16::try_from(y).expect("on screen"),
            )
        }

        fn move_to(&mut self, x: i32, y: i32) -> Option<ShellAction> {
            let (x, y) = Self::point(x, y);
            self.input(&InputEvent::PointerMove { x, y })
        }

        fn press(&mut self, x: i32, y: i32, button: MouseButton) -> Option<ShellAction> {
            let (x, y) = Self::point(x, y);
            self.input(&InputEvent::PointerDown { x, y, button })
        }

        fn release(&mut self, x: i32, y: i32, button: MouseButton) -> Option<ShellAction> {
            let (x, y) = Self::point(x, y);
            self.input(&InputEvent::PointerUp { x, y, button })
        }

        fn down(&mut self, x: i32, y: i32) -> Option<ShellAction> {
            self.press(x, y, MouseButton::Left)
        }

        fn up(&mut self, x: i32, y: i32) -> Option<ShellAction> {
            self.release(x, y, MouseButton::Left)
        }

        fn click(&mut self, x: i32, y: i32) -> Option<ShellAction> {
            self.down(x, y);
            self.up(x, y)
        }

        fn drag(&mut self, from: (i32, i32), to: (i32, i32)) {
            self.down(from.0, from.1);
            self.move_to(i32::midpoint(from.0, to.0), i32::midpoint(from.1, to.1));
            self.move_to(to.0, to.1);
            self.up(to.0, to.1);
        }

        fn key(&mut self, code: &str, down: bool) -> Option<ShellAction> {
            let code = code.to_owned();
            self.input(&if down {
                InputEvent::KeyDown { keysym: 0, code }
            } else {
                InputEvent::KeyUp { keysym: 0, code }
            })
        }

        fn rect(&self, id: WindowId) -> Rect {
            self.wm.window(id).expect("window").rect()
        }

        fn placement(&self, id: WindowId) -> Placement {
            self.wm.window(id).expect("window").placement()
        }

        /// What the app in `window` gets for the pointer at `x`, `y`.
        fn to_app(&self, window: WindowId, x: i32, y: i32) -> ShellAction {
            let client = self.wm.client_rect(self.wm.window(window).expect("window"));
            ShellAction::Pointer {
                window,
                x: x - client.x(),
                y: y - client.y(),
            }
        }
    }

    fn titlebar(rect: Rect) -> (i32, i32) {
        (rect.x() + rect.width() / 2, rect.y() + TITLEBAR_HEIGHT / 2)
    }

    #[test]
    fn dragging_the_titlebar_moves_the_window() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("Browser");
        let before = desk.rect(id);
        let grab = titlebar(before);
        desk.drag(grab, (grab.0 + 100, grab.1 + 50));
        let after = desk.rect(id);
        assert_eq!((after.x(), after.y()), (before.x() + 100, before.y() + 50));
        assert_eq!(
            (after.width(), after.height()),
            (before.width(), before.height())
        );
        assert_eq!(desk.placement(id), Placement::Normal);
    }

    #[test]
    fn dragging_to_a_side_edge_previews_then_snaps_to_half_and_drags_back_out() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("Browser");
        let floating = desk.rect(id);
        let work = desk.wm.work_area();

        let grab = titlebar(floating);
        desk.down(grab.0, grab.1);
        desk.move_to(grab.0 - 40, grab.1);
        assert_eq!(desk.wm.snap_preview(), None);
        desk.move_to(0, grab.1);
        let preview = desk.wm.snap_preview().expect("snap preview");
        assert_eq!(
            preview,
            Rect::new_clamped(0, 0, work.width() / 2, work.height())
        );
        desk.up(0, grab.1);
        assert_eq!(desk.placement(id), Placement::SnappedLeft);
        assert_eq!(desk.rect(id), preview);
        assert_eq!(desk.wm.snap_preview(), None);

        // Dragging down restores the floating size under the pointer.
        let snapped = desk.rect(id);
        let grab = (snapped.x() + snapped.width() / 4, snapped.y() + 10);
        desk.down(grab.0, grab.1);
        desk.move_to(grab.0 + 20, grab.1 + 200);
        let restored = desk.rect(id);
        assert_eq!(desk.placement(id), Placement::Normal);
        assert_eq!(
            (restored.width(), restored.height()),
            (floating.width(), floating.height())
        );
        assert!(restored.contains(grab.0 + 20, grab.1 + 200));
        assert_eq!(restored.x(), grab.0 + 20 - floating.width() / 4);
        desk.up(grab.0 + 20, grab.1 + 200);
    }

    #[test]
    fn dragging_to_the_top_maximizes_and_double_click_toggles() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("Files");
        let floating = desk.rect(id);
        let grab = titlebar(floating);
        desk.drag(grab, (600, 0));
        assert_eq!(desk.placement(id), Placement::Maximized);
        assert_eq!(desk.rect(id), desk.wm.work_area());

        let bar = titlebar(desk.rect(id));
        desk.click(bar.0, bar.1);
        desk.click(bar.0, bar.1);
        assert_eq!(desk.placement(id), Placement::Normal);
        assert_eq!(desk.rect(id).width(), floating.width());

        desk.now += Duration::from_secs(1);
        let bar = titlebar(desk.rect(id));
        desk.click(bar.0, bar.1);
        desk.click(bar.0, bar.1);
        assert_eq!(desk.placement(id), Placement::Maximized);
    }

    #[test]
    fn edges_and_corners_resize_with_directional_cursors() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("Editor");
        let start = desk.rect(id);

        desk.move_to(start.right() - 1, start.bottom() - 1);
        assert_eq!(desk.wm.cursor(), "nwse-resize");
        desk.move_to(start.right() + 2, start.y() + 200);
        assert_eq!(desk.wm.cursor(), "ew-resize");
        desk.move_to(start.x() + 300, start.y());
        assert_eq!(desk.wm.cursor(), "ns-resize");
        desk.move_to(start.right() - 2, start.y() + 2);
        assert_eq!(desk.wm.cursor(), "nesw-resize");
        desk.move_to(start.x() + 300, start.y() + 200);
        assert_eq!(desk.wm.cursor(), "default");

        desk.drag(
            (start.right() - 1, start.bottom() - 1),
            (start.right() + 59, start.bottom() + 39),
        );
        let grown = desk.rect(id);
        assert_eq!((grown.x(), grown.y()), (start.x(), start.y()));
        assert_eq!(
            (grown.width(), grown.height()),
            (start.width() + 60, start.height() + 40)
        );

        // The left edge stops at the minimum width, anchored on the right.
        desk.drag(
            (grown.x(), grown.y() + 200),
            (grown.right() - 10, grown.y() + 200),
        );
        let shrunk = desk.rect(id);
        assert_eq!(shrunk.width(), MIN_WIDTH);
        assert_eq!(shrunk.right(), grown.right());
    }

    #[test]
    fn a_window_whose_app_draws_its_frame_is_all_app_but_its_resize_edges() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("Editor");
        desk.wm.set_decorated(id, false);
        let rect = desk.rect(id);
        let window = desk.wm.window(id).expect("window");
        assert!(!window.is_decorated());
        assert_eq!(desk.wm.client_rect(window), rect);

        // Where the shell's titlebar and close button would be, the app
        // gets the press.
        let (close, _) = desk
            .wm
            .title_buttons(rect)
            .expect("buttons")
            .into_iter()
            .map(|(button, area)| (area, button))
            .find(|&(_, button)| button == TitleButton::Close)
            .expect("close");
        let at = (close.x() + 5, close.y() + 5);
        assert_eq!(desk.down(at.0, at.1), Some(desk.to_app(id, at.0, at.1)));
        assert_eq!(desk.up(at.0, at.1), Some(desk.to_app(id, at.0, at.1)));
        let bar = titlebar(rect);
        desk.drag(bar, (bar.0 + 100, bar.1 + 50));
        assert_eq!(desk.rect(id), rect, "a drag in the app is the app's");

        // Its edges still resize it.
        desk.move_to(rect.right() + 2, rect.y() + 200);
        assert_eq!(desk.wm.cursor(), "ew-resize");

        // Asking for a client size gets that frame, with no titlebar added.
        desk.wm.request_client_size(id, 500, 300);
        assert_eq!((desk.rect(id).width(), desk.rect(id).height()), (500, 300));
        desk.wm.set_decorated(id, true);
        let window = desk.wm.window(id).expect("window");
        assert_eq!(
            desk.wm.client_rect(window).height(),
            300 - TITLEBAR_HEIGHT,
            "the shell's titlebar comes back"
        );
    }

    #[test]
    fn an_app_moves_its_window_with_the_held_pointer_and_it_snaps() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("Editor");
        desk.wm.set_decorated(id, false);
        let before = desk.rect(id);
        let grab = (before.x() + 200, before.y() + 10);
        desk.down(grab.0, grab.1);
        assert!(desk.wm.begin_move(id));
        assert_eq!(desk.move_to(grab.0 + 100, grab.1 + 50), None);
        let moved = desk.rect(id);
        assert_eq!((moved.x(), moved.y()), (before.x() + 100, before.y() + 50));
        // Released at the screen's left edge, it snaps to the left half.
        desk.move_to(0, grab.1 + 50);
        assert!(desk.wm.snap_preview().is_some());
        assert_eq!(desk.up(0, grab.1 + 50), None);
        assert_eq!(desk.placement(id), Placement::SnappedLeft);

        // From a snapped place, it tears off at its floating size.
        let snapped = desk.rect(id);
        let grab = (snapped.x() + 40, snapped.y() + 10);
        desk.down(grab.0, grab.1);
        assert!(desk.wm.begin_move(id));
        desk.move_to(grab.0 + 300, grab.1 + 200);
        assert_eq!(desk.placement(id), Placement::Normal);
        assert_eq!(desk.rect(id).width(), before.width());
        desk.up(grab.0 + 300, grab.1 + 200);
        // The next press goes to the app again.
        let rect = desk.rect(id);
        let inside = (rect.x() + 50, rect.y() + 50);
        assert_eq!(
            desk.down(inside.0, inside.1),
            Some(desk.to_app(id, inside.0, inside.1))
        );
    }

    #[test]
    fn an_app_resizes_its_floating_window_by_the_edges_it_names() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("Editor");
        desk.wm.set_decorated(id, false);
        let before = desk.rect(id);
        let corner = (before.right() - 10, before.bottom() - 10);
        desk.down(corner.0, corner.1);
        let edges =
            ResizeEdges::new(Some(Horizontal::Right), Some(Vertical::Bottom)).expect("a corner");
        assert!(desk.wm.begin_resize(id, edges));
        assert_eq!(desk.wm.cursor(), "nwse-resize");
        assert!(desk.wm.is_resizing(id));
        desk.move_to(corner.0 + 60, corner.1 + 40);
        desk.up(corner.0 + 60, corner.1 + 40);
        let after = desk.rect(id);
        assert_eq!((after.x(), after.y()), (before.x(), before.y()));
        assert_eq!(
            (after.width(), after.height()),
            (before.width() + 60, before.height() + 40)
        );
        assert!(!desk.wm.is_resizing(id));
        assert_eq!(ResizeEdges::new(None, None), None);
    }

    #[test]
    fn apps_cannot_move_or_resize_windows_the_shell_cannot() {
        let edges = ResizeEdges::new(Some(Horizontal::Left), None).expect("an edge");
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("Editor");
        desk.wm.set_maximized(id, true);
        assert!(!desk.wm.begin_resize(id, edges), "a maximized window");
        desk.wm.minimize_window(id);
        assert!(!desk.wm.begin_move(id), "a minimized window");
        assert!(!desk.wm.begin_resize(id, edges));

        let theme = Theme::Config(Box::new(ThemeConfig {
            chrome: Some(WindowChrome::Borderless),
            ..ThemeConfig::default()
        }));
        let mut desk = Desk::new(theme);
        let id = desk.wm.add_window("Kiosk");
        assert!(!desk.wm.begin_move(id), "borderless chrome");
        assert!(!desk.wm.begin_resize(id, edges));
    }

    #[test]
    fn titlebar_buttons_follow_the_theme_and_act_on_release() {
        let theme = Theme::Config(Box::new(ThemeConfig {
            window_controls: Some(WindowControlsPosition::Left),
            ..ThemeConfig::default()
        }));
        let mut desk = Desk::new(theme);
        let id = desk.wm.add_window("Terminal");
        let rect = desk.rect(id);
        let [(first, close), (_, minimize), (_, maximize)] =
            desk.wm.title_buttons(rect).expect("buttons");
        assert_eq!(first, TitleButton::Close);
        assert_eq!(close.x(), rect.x() + TITLEBAR_BUTTON_INSET);
        assert_eq!(
            (close.width(), close.height()),
            (TITLEBAR_BUTTON, TITLEBAR_BUTTON)
        );

        desk.move_to(close.x() + 5, close.y() + 5);
        assert_eq!(desk.wm.hover(), Some(Hover::Button(id, TitleButton::Close)));
        // Released away from the button: nothing happens.
        desk.down(close.x() + 5, close.y() + 5);
        assert_eq!(desk.up(close.x() + 300, close.y() + 200), None);
        assert_eq!(
            desk.click(close.x() + 5, close.y() + 5),
            Some(ShellAction::Close(id))
        );

        desk.click(maximize.x() + 5, maximize.y() + 5);
        assert_eq!(desk.placement(id), Placement::Maximized);
        let rect = desk.rect(id);
        let [_, (_, minimize_now), _] = desk.wm.title_buttons(rect).expect("buttons");
        assert_ne!(minimize_now, minimize);
        desk.click(minimize_now.x() + 5, minimize_now.y() + 5);
        assert!(desk.wm.window(id).expect("window").is_minimized());
        assert_eq!(desk.wm.focused(), None);

        let hidden = Theme::Config(Box::new(ThemeConfig {
            window_controls: Some(WindowControlsPosition::Hidden),
            ..ThemeConfig::default()
        }));
        desk.wm.set_theme(hidden);
        assert!(desk.wm.title_buttons(rect).is_none());
    }

    #[test]
    fn taskbar_pills_focus_minimize_and_restore_and_the_launcher_opens_the_menu() {
        let mut desk = Desk::new(Theme::default());
        let first = desk.wm.add_window("One");
        let second = desk.wm.add_window("Two");
        let layout = desk.wm.taskbar_layout().expect("taskbar");
        assert_eq!(layout.bar.bottom(), i32::from(HEIGHT));
        let pill = |id| {
            let (_, rect) = *layout
                .pills
                .iter()
                .find(|(pill, _)| *pill == id)
                .expect("pill");
            (rect.x() + 4, rect.y() + 4)
        };

        assert_eq!(desk.wm.focused(), Some(second));
        let (x, y) = pill(first);
        desk.click(x, y);
        assert_eq!(desk.wm.focused(), Some(first));
        desk.click(x, y);
        assert!(desk.wm.window(first).expect("window").is_minimized());
        assert_eq!(desk.wm.focused(), Some(second));
        desk.click(x, y);
        assert_eq!(desk.wm.focused(), Some(first));

        let launcher = layout.launcher;
        assert_eq!(desk.down(launcher.x() + 2, launcher.y() + 2), None);
        assert!(desk.wm.launcher_menu().is_some());
    }

    fn entry(id: &str, name: &str, comment: Option<&str>, is_browser: bool) -> AppEntry {
        AppEntry {
            id: id.to_owned(),
            name: name.to_owned(),
            comment: comment.map(str::to_owned),
            program: id.into(),
            args: vec!["--from-menu".into()],
            is_browser,
            icon: None,
            icon_name: None,
            ..AppEntry::default()
        }
    }

    /// A desk offering a browser and three apps, in the menu's order.
    fn desk_with_apps(theme: Theme) -> Desk {
        let mut desk = Desk::new(theme);
        desk.wm.set_apps(vec![
            AppEntry {
                icon: Pixmap::new(4, 4).map(Arc::new),
                icon_name: None,
                ..entry("chromium", "Chromium", Some("Browse the web"), true)
            },
            entry("calc", "Calculator", Some("Do sums"), false),
            entry("editor", "Text Editor", Some("Edit plain text"), false),
            entry("files", "Files", None, false),
        ]);
        desk
    }

    impl Desk {
        fn launcher(&self) -> (i32, i32) {
            let launcher = self.wm.taskbar_layout().expect("taskbar").launcher;
            (launcher.x() + 4, launcher.y() + 4)
        }

        fn open_menu(&mut self) {
            let (x, y) = self.launcher();
            assert_eq!(self.click(x, y), None, "the launcher only opens the menu");
            assert!(self.wm.launcher_menu().is_some());
        }

        fn menu(&self) -> LauncherMenuLayout {
            self.wm.launcher_menu_layout().expect("open")
        }

        /// The middle of the menu's `index`th shown app.
        fn item(&self, index: usize) -> (i32, i32) {
            let (_, item) = self.menu().items().nth(index).expect("shown");
            (item.x() + item.width() / 2, item.y() + item.height() / 2)
        }

        fn selected(&self) -> Option<usize> {
            self.wm.launcher_menu().expect("open").selected
        }

        fn matches(&self) -> Vec<String> {
            self.wm
                .launcher_matches()
                .map(|app| app.name.clone())
                .collect()
        }

        fn tap(&mut self, code: &str) -> Option<ShellAction> {
            let action = self.key(code, true);
            self.key(code, false);
            action
        }

        fn type_keysyms(&mut self, text: &str) {
            for typed in text.chars() {
                let keysym = u32::from(typed);
                let code = "KeyQ".to_owned();
                assert_eq!(
                    self.input(&InputEvent::KeyDown { keysym, code }),
                    None,
                    "typing goes to the menu"
                );
            }
        }
    }

    fn launched(name: &str) -> impl Fn(&Option<ShellAction>) -> bool + '_ {
        move |action| matches!(action, Some(ShellAction::LaunchApp(app)) if app.name == name)
    }

    /// Every app's button is the same compact square: the pinned apps
    /// first, each kept in its place, then after a gap the running apps
    /// not pinned, in the order they opened; past what fits, as many as
    /// fit, clear of the tray.
    #[test]
    fn the_taskbar_shows_pinned_apps_then_running_ones_as_uniform_buttons() {
        let mut desk = desk_with_apps(Theme::default());
        desk.wm
            .set_pinned_apps(vec!["files".to_owned(), "calc".to_owned()]);
        let doc = desk.wm.add_window("Doc");
        let long = desk
            .wm
            .add_window("A window with a very long title indeed, never cut short");
        let layout = desk.wm.taskbar_layout().expect("taskbar");
        let bar = layout.bar;
        let y = bar.y() + 7;
        assert_eq!(
            layout.launcher,
            Rect::new_clamped(8, y, 36, 36),
            "a rounded square, as much glass above it as below under the bar's top edge"
        );
        let button = |x| Rect::new_clamped(x, y, TASK_BUTTON, BAR.item);
        let left = layout.launcher.right() + BAR.edge;
        let step = TASK_BUTTON + BAR.gap;
        assert_eq!(layout.pinned, [(0, button(left)), (1, button(left + step))]);
        let first = left + 2 * step;
        assert_eq!(
            layout.pills,
            [(doc, button(first)), (long, button(first + step))],
            "as wide as each other, whatever their titles, one gap apart as the pinned are"
        );

        // A pinned app's window goes under its button: nothing moves.
        let files = desk.wm.add_window("Files");
        desk.wm.set_app_id(files, "files");
        let after = desk.wm.taskbar_layout().expect("taskbar");
        assert_eq!((after.pinned, after.pills), (layout.pinned, layout.pills));
        assert_eq!(desk.wm.task_windows(Task::Pinned(0)), [files]);

        for index in 0..60 {
            desk.wm.add_window(format!("Window number {index}"));
        }
        let layout = desk.wm.taskbar_layout().expect("taskbar");
        assert_eq!(
            layout.pinned,
            [(0, button(left))],
            "the running pinned app keeps its place, the idle one gives its room to running apps"
        );
        let clock = layout.clock.expect("the clock");
        let last = layout.pills.last().expect("a button").1;
        assert!(
            last.right() <= clock.x() - BAR.edge,
            "{last:?} reaches {clock:?}"
        );
        assert!(
            clock.x() - BAR.edge - last.right() < step,
            "no room left for another"
        );
    }

    /// The tray holds only the clock, which opens the Control Center, and
    /// Show desktop's sliver, apart and each hovered on its own; the
    /// sliver keeps to the bar's very end, and the app buttons get the
    /// room they leave.
    #[test]
    fn the_tray_lays_out_the_clock_and_show_desktop_apart() {
        let width = i32::from(WIDTH);
        for clock in [true, false] {
            let mut desk = Desk::new(Theme::Config(Box::new(ThemeConfig {
                clock: Some(clock),
                ..ThemeConfig::default()
            })));
            let layout = desk.wm.taskbar_layout().expect("taskbar");
            let bar = layout.bar;
            let sliver = layout.show_desktop;
            assert_eq!(
                sliver,
                Rect::new_clamped(
                    width - SHOW_DESKTOP_WIDTH,
                    bar.y(),
                    SHOW_DESKTOP_WIDTH,
                    bar.height()
                )
            );
            let button = layout.clock.expect("control center button");
            assert_eq!(button.width(), if clock { CLOCK_WIDTH } else { BAR.item });
            assert_eq!(button.right(), sliver.x() - SHOW_DESKTOP_GAP);
            assert_eq!((button.y(), button.height()), (bar.y() + 7, BAR.item));
            let tray = layout.clock.map_or(sliver.x(), Rect::x);
            for _ in 0..60 {
                desk.wm.add_window("Window");
            }
            let layout = desk.wm.taskbar_layout().expect("taskbar");
            let last = layout.pills.last().expect("a button").1;
            assert!(
                last.right() <= tray - BAR.edge,
                "{last:?} reaches the tray at {tray}"
            );

            for (part, hover) in [
                (layout.clock, Hover::Clock),
                (Some(sliver), Hover::ShowDesktop),
            ] {
                let Some(part) = part else { continue };
                desk.move_to(tray - 2, bar.y() + 20);
                assert_eq!(desk.wm.hover(), None, "the bar before the tray");
                desk.wm.take_damage();
                desk.move_to(part.x() + 2, part.y() + 2);
                assert_eq!(desk.wm.hover(), Some(hover));
                assert_eq!(desk.wm.take_damage(), vec![part]);
            }
        }
    }

    /// Animations set off on the tick after a change, and are drawn
    /// settled by anything that never ticks; settled, nothing runs.
    #[test]
    fn the_taskbars_marks_and_glow_ease_on_a_tick_and_settle() {
        let mut desk = Desk::new(Theme::default());
        let start = Instant::now();
        let first = desk.wm.add_window("Files");
        let second = desk.wm.add_window("Mail");
        desk.wm.tick(start);
        let start = start + Duration::from_secs(1);
        while desk.wm.tick(start) {}
        desk.wm.focus_window(first);
        assert!(desk.wm.tick(start), "focus moved: the marks glide");
        assert!(desk.wm.tick(start + MARK_GLIDE / 2));
        let mark = |desk: &Desk, id| {
            desk.wm
                .task_mark(&desk.wm.task_windows(Task::Windows(id)))
                .0
        };
        assert!(mark(&desk, first) > RESTING_MARK && mark(&desk, first) < ACTIVE_MARK);
        assert!(mark(&desk, second) > RESTING_MARK && mark(&desk, second) < ACTIVE_MARK);
        let start = start + Duration::from_secs(1);
        while desk.wm.tick(start) {}
        assert!(!desk.wm.tick(start), "nothing to animate");
        assert!((mark(&desk, first) - ACTIVE_MARK).abs() < f32::EPSILON);
        assert!((mark(&desk, second) - RESTING_MARK).abs() < f32::EPSILON);

        let button = desk
            .wm
            .taskbar_layout()
            .and_then(|layout| layout.task(Task::Windows(second)))
            .expect("a button");
        desk.move_to(button.x() + 2, button.y() + 2);
        let hover = Hover::Pill(second);
        assert!(
            (desk.wm.taskbar_glow(hover) - 1.0).abs() < f32::EPSILON,
            "settled untimed"
        );
        assert!(desk.wm.tick(start), "the glow sets off");
        desk.wm.take_damage();
        assert!(desk.wm.tick(start + FAST / 2));
        let glow = desk.wm.taskbar_glow(hover);
        assert!(glow > 0.0 && glow < 1.0, "{glow}");
        let bar = desk.wm.taskbar_layout().expect("taskbar").bar;
        assert!(
            desk.wm
                .take_damage()
                .iter()
                .any(|rect| rect.contains(bar.x() + 1, bar.y() + 1))
        );
        let done = start + FAST;
        while desk.wm.tick(done) {}
        desk.wm.take_damage();
        assert!(!desk.wm.tick(done));
        assert_eq!(desk.wm.take_damage(), [], "then nothing");
        assert!((desk.wm.taskbar_glow(hover) - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn a_windows_app_id_picks_its_icon_and_redraws_its_button() {
        let mut desk = desk_with_apps(Theme::default());
        let id = desk.wm.add_window("Untitled");
        assert_eq!(
            desk.wm.window_icon(desk.wm.window(id).expect("window")),
            AppIcon::for_window("", "Untitled")
        );
        desk.wm.take_damage();
        desk.wm.set_app_id(id, "Chromium");
        assert_eq!(desk.wm.window(id).expect("window").app_id(), "Chromium");
        let browser = AppIcon::for_app(&desk.wm.apps()[0]);
        assert!(matches!(browser, AppIcon::Image(_)), "{browser:?}");
        assert_eq!(
            desk.wm.window_icon(desk.wm.window(id).expect("window")),
            browser
        );
        let (_, pill) = desk.wm.taskbar_layout().expect("taskbar").pills[0];
        let rect = desk.wm.window(id).expect("window").rect();
        let titlebar = Rect::new_clamped(rect.x(), rect.y(), rect.width(), TITLEBAR_HEIGHT);
        let damage = desk.wm.take_damage();
        assert!(
            damage
                .iter()
                .any(|&damaged| damaged.intersect(pill).is_some())
                && damage
                    .iter()
                    .any(|&damaged| damaged.intersect(titlebar).is_some()),
            "{damage:?}"
        );
        desk.wm.set_app_id(id, "Chromium");
        assert_eq!(desk.wm.take_damage(), [], "the same app id again");
        // Another of the browser's family names the browser too.
        desk.wm.set_app_id(id, "Chromium-Browser");
        assert_eq!(
            desk.wm.window_icon(desk.wm.window(id).expect("window")),
            browser
        );
        // A Start menu app with that id lends its icon.
        desk.wm.set_app_id(id, "CALC");
        let calculator = AppIcon::for_app(&desk.wm.apps()[1]);
        assert_eq!(
            desk.wm.window_icon(desk.wm.window(id).expect("window")),
            calculator
        );
    }

    #[test]
    fn the_launcher_toggles_the_menu_at_the_left_just_above_the_taskbar() {
        let mut desk = desk_with_apps(Theme::default());
        assert!(desk.wm.launcher_menu_layout().is_none());
        desk.wm.take_damage();
        desk.open_menu();
        let menu = desk.menu();
        let bar = desk.wm.taskbar_layout().expect("taskbar").bar;
        assert_eq!(menu.card.x(), 8, "lined up with the launcher");
        assert_eq!(menu.card.width(), MENU_WIDTH);
        assert_eq!(menu.card.bottom(), bar.y() - MENU_MARGIN);
        // Two rows of four tiles, the four apps in the first.
        assert!(menu.grid);
        assert_eq!(menu.body.height(), 2 * TILE_HEIGHT + TILE_ROW_GAP);
        assert_eq!(menu.card.height(), 110 + menu.body.height());
        let tiles: Vec<Rect> = menu.items().map(|(_, tile)| tile).collect();
        assert_eq!(tiles.len(), 4);
        assert_eq!(tiles[0].width(), 97);
        assert_eq!(tiles[1].x(), tiles[0].right() + TILE_COLUMN_GAP);
        assert!(tiles.iter().all(|tile| tile.y() == menu.body.y()));
        assert!(menu.card.contains(menu.search.x(), menu.search.y()));
        assert_eq!(
            menu.body.bottom(),
            menu.card.bottom() - MENU_INSET,
            "the apps, then just the card's padding"
        );
        assert_eq!(desk.selected(), None, "nothing picked yet");
        let damage = desk.wm.take_damage();
        assert!(
            damage
                .iter()
                .any(|rect| rect.contains(menu.card.x(), menu.card.y())),
            "the menu is drawn"
        );

        // Typing lists results in a card of the same size.
        desk.type_keysyms("c");
        let typed = desk.menu();
        assert!(!typed.grid);
        assert_eq!(typed.card, menu.card);
        assert_eq!(typed.items().count(), 2, "{:?}", desk.matches());

        let (x, y) = desk.launcher();
        assert_eq!(desk.click(x, y), None);
        assert!(
            desk.wm.launcher_menu().is_none(),
            "clicked again, it closes"
        );
        assert!(
            desk.wm
                .take_damage()
                .iter()
                .any(|rect| rect.contains(menu.card.x(), menu.card.y())),
            "where it was is redrawn"
        );

        // With the taskbar on top, it opens below it.
        desk.wm.set_theme(Theme::Config(Box::new(ThemeConfig {
            taskbar: Some(TaskbarPosition::Top),
            ..ThemeConfig::default()
        })));
        desk.open_menu();
        let bar = desk.wm.taskbar_layout().expect("taskbar").bar;
        assert_eq!(desk.menu().card.y(), bar.bottom() + MENU_MARGIN);
        assert_eq!(desk.menu().card.x(), 8);
    }

    #[test]
    fn the_menu_fits_narrow_and_short_screens_with_four_columns() {
        let mut desk = desk_with_many_apps();
        desk.open_menu();
        assert_eq!(desk.menu().items().count(), 3 * MENU_COLUMNS, "three rows");

        desk.wm.resize_viewport(360, 300);
        desk.open_menu();
        let menu = desk.menu();
        assert_eq!(menu.card.x(), 8);
        assert_eq!(menu.card.width(), 360 - 16);
        assert_eq!(menu.items().count(), MENU_COLUMNS, "one row of four");
        let tiles: Vec<Rect> = menu.items().map(|(_, tile)| tile).collect();
        assert!(
            tiles
                .iter()
                .all(|tile| menu.body.contains(tile.x(), tile.y()))
        );
        assert!(
            tiles
                .last()
                .is_some_and(|tile| tile.right() <= menu.body.right())
        );
        assert!(menu.card.y() >= 0);
        desk.type_keysyms("app");
        let results = desk.menu();
        assert_eq!(results.card, menu.card, "the same size while searching");
        assert_eq!(results.items().count(), 2, "two results fit");
    }

    #[test]
    fn a_click_elsewhere_or_escape_closes_the_menu() {
        let mut desk = desk_with_apps(Theme::default());
        let window = desk.wm.add_window("Doc");
        let client = desk.wm.client_rect(desk.wm.window(window).expect("window"));

        desk.open_menu();
        // A press on the menu but off its apps keeps it open, and nothing
        // behind it hears it.
        let search = desk.menu().search;
        assert_eq!(desk.click(search.x() + 4, search.y() + 4), None);
        assert!(desk.wm.launcher_menu().is_some());
        let card = desk.menu().card;
        assert_eq!(desk.click(card.x() + 40, card.bottom() - 4), None);
        assert!(desk.wm.launcher_menu().is_some());

        // A press elsewhere closes it and then does what it does.
        let (x, y) = (client.right() - 10, client.y() + 10);
        assert!(!desk.menu().card.contains(x, y));
        assert_eq!(desk.down(x, y), Some(desk.to_app(window, x, y)));
        desk.up(x, y);
        assert!(desk.wm.launcher_menu().is_none());

        desk.open_menu();
        assert_eq!(desk.tap("Escape"), None);
        assert!(desk.wm.launcher_menu().is_none());
        // Closed, keys go to the focused window again.
        assert_eq!(desk.tap("KeyA"), Some(ShellAction::Key { window }));
    }

    #[test]
    fn clicking_an_app_starts_it_and_closes_the_menu() {
        let mut desk = desk_with_apps(Theme::default());
        desk.open_menu();
        let (x, y) = desk.item(2);
        // Hovering highlights it without picking it for the keyboard.
        desk.move_to(x, y);
        let menu = desk.wm.launcher_menu().expect("open");
        assert_eq!((menu.hovered, menu.selected), (Some(2), None));
        // It starts on release over it, not on the press.
        assert_eq!(desk.down(x, y), None);
        assert_eq!(desk.wm.pressed_tile(), Some(2));
        let released = desk.up(x, y);
        assert!(launched("Text Editor")(&released), "{released:?}");
        assert!(desk.wm.launcher_menu().is_none());
        assert_eq!(desk.wm.pressed_tile(), None);

        // Pressed, then slid off before the release, it is let go.
        desk.open_menu();
        let (other_x, other_y) = desk.item(3);
        assert_eq!(desk.down(x, y), None);
        desk.move_to(other_x, other_y);
        assert_eq!(desk.wm.pressed_tile(), None, "off it, it looks let go");
        desk.wm.take_damage();
        desk.move_to(x, y);
        assert_eq!(desk.wm.pressed_tile(), Some(2), "back on it, pressed");
        let tile = desk.menu().item(2).expect("tile");
        let damage = desk.wm.take_damage();
        assert!(damage.iter().any(|rect| rect.intersect(tile) == Some(tile)));
        desk.move_to(other_x, other_y);
        assert_eq!(desk.up(other_x, other_y), None);
        assert!(desk.wm.launcher_menu().is_some(), "still open");
        assert_eq!(desk.wm.pressed_tile(), None);

        // Typing while it is held lets it go: the release starts nothing.
        assert_eq!(desk.down(x, y), None);
        desk.type_keysyms("e");
        assert_eq!(desk.wm.pressed_tile(), None);
        assert_eq!(desk.up(x, y), None);
        assert!(desk.wm.launcher_menu().is_some(), "still open");
        // As does closing the menu.
        desk.tap("Backspace");
        assert_eq!(desk.down(x, y), None);
        desk.tap("Escape");
        assert!(desk.wm.launcher_menu().is_none());
        desk.open_menu();
        assert_eq!(desk.up(x, y), None);
        assert!(desk.wm.launcher_menu().is_some(), "still open");
    }

    #[test]
    fn typing_filters_the_apps_and_backspace_brings_them_back() {
        let mut desk = desk_with_apps(Theme::default());
        let window = desk.wm.add_window("Doc");
        desk.open_menu();
        // By name or description, ignoring case, keysyms or not.
        desk.type_keysyms("TE");
        assert_eq!(desk.matches(), ["Text Editor"]);
        assert_eq!(desk.selected(), Some(0), "the best match is picked");
        assert_eq!(desk.tap("Backspace"), None);
        assert_eq!(desk.wm.launcher_menu().expect("open").query, "T");
        assert_eq!(desk.tap("Backspace"), None);
        assert_eq!(desk.matches().len(), 4);
        assert_eq!(desk.selected(), None, "an empty search picks nothing");

        for code in ["ShiftLeft", "KeyS"] {
            desk.key(code, true);
        }
        desk.key("KeyS", false);
        desk.key("ShiftLeft", false);
        desk.tap("KeyU");
        desk.tap("KeyM");
        assert_eq!(desk.wm.launcher_menu().expect("open").query, "Sum");
        assert_eq!(desk.matches(), ["Calculator"]);
        desk.tap("KeyX");
        assert_eq!(desk.matches(), Vec::<String>::new());
        assert!(
            desk.menu().items().next().is_none(),
            "nothing listed, not nothing shown"
        );
        assert_eq!(desk.tap("Enter"), None, "nothing to start");
        assert!(desk.wm.launcher_menu().is_some());

        // Chords type nothing, and no key reached the window meanwhile.
        desk.key("ControlLeft", true);
        desk.tap("KeyA");
        desk.key("ControlLeft", false);
        assert_eq!(desk.wm.launcher_menu().expect("open").query, "Sumx");
        desk.tap("Escape");
        assert_eq!(desk.tap("KeyB"), Some(ShellAction::Key { window }));
    }

    #[test]
    fn the_search_ranks_names_before_descriptions() {
        let mut desk = Desk::new(Theme::default());
        desk.wm.set_apps(vec![
            entry("chromium", "Chromium", Some("Browse the web"), true),
            entry("closet", "Closet", None, false),
            entry("server", "My Server", None, false),
            entry("shell", "Sea Shell", None, false),
            entry(
                "hotseat-settings",
                "Settings",
                Some("Taskbar and windows"),
                false,
            ),
        ]);
        desk.open_menu();
        desk.type_keysyms("se");
        // Names that start with it, in the menu's order; then a word that
        // does, a name that holds it, and a description that does.
        assert_eq!(
            desk.matches(),
            ["Sea Shell", "Settings", "My Server", "Closet", "Chromium"]
        );
        desk.type_keysyms("tt");
        assert_eq!(desk.matches(), ["Settings"]);
    }

    #[test]
    fn arrows_pick_an_app_and_enter_starts_it() {
        let mut desk = desk_with_apps(Theme::default());
        desk.open_menu();
        assert_eq!(desk.tap("Enter"), None, "nothing picked yet");
        assert!(desk.wm.launcher_menu().is_some());
        // In the grid: across a row, stopping at its ends.
        desk.tap("ArrowRight");
        assert_eq!(desk.selected(), Some(0), "the first arrow picks the first");
        desk.tap("ArrowRight");
        desk.tap("ArrowRight");
        desk.tap("ArrowLeft");
        assert_eq!(desk.selected(), Some(1));
        desk.tap("ArrowDown");
        desk.tap("ArrowUp");
        assert_eq!(desk.selected(), Some(1), "no row above or below");
        for _ in 0..3 {
            desk.tap("ArrowLeft");
        }
        assert_eq!(desk.selected(), Some(0));
        desk.tap("Tab");
        let started = desk.tap("Enter");
        assert!(launched("Calculator")(&started), "{started:?}");
        assert!(desk.wm.launcher_menu().is_none());

        // In the results: up and down, one at a time.
        desk.open_menu();
        desk.type_keysyms("e");
        assert_eq!(desk.matches(), ["Text Editor", "Files", "Chromium"]);
        desk.tap("ArrowDown");
        desk.tap("ArrowRight");
        assert_eq!(desk.selected(), Some(1));
        desk.tap("ArrowDown");
        desk.tap("ArrowDown");
        let started = desk.tap("Enter");
        assert!(launched("Chromium")(&started), "{started:?}");
    }

    #[test]
    fn rows_scroll_to_keep_the_choice_in_view_and_with_the_wheel() {
        let mut desk = desk_with_many_apps();
        desk.open_menu();
        assert_eq!(desk.menu().items().count(), 12);
        // Down four rows from the first tile: the grid scrolls a row.
        for _ in 0..4 {
            desk.tap("ArrowDown");
        }
        assert_eq!(desk.selected(), Some(12));
        let shown: Vec<usize> = desk.menu().items().map(|(index, _)| index).collect();
        assert_eq!(shown, (4..16).collect::<Vec<_>>());
        let (x, y) = desk.item(11);
        assert!(launched("App 15")(&desk.click(x, y)));

        // The wheel scrolls by rows, as far as the last.
        desk.open_menu();
        let body = desk.menu().body;
        let (x, y) = Desk::point(body.x() + 10, body.y() + 10);
        let wheel = |desk: &mut Desk, dy| {
            desk.input(&InputEvent::Wheel {
                x,
                y,
                dx: 0,
                dy,
                continuous: false,
            })
        };
        assert_eq!(wheel(&mut desk, 120), None);
        assert_eq!(desk.menu().items().next().map(|(index, _)| index), Some(4));
        for _ in 0..5 {
            wheel(&mut desk, 120);
        }
        let shown: Vec<usize> = desk.menu().items().map(|(index, _)| index).collect();
        assert_eq!(shown, (8..20).collect::<Vec<_>>(), "the last rows");
        wheel(&mut desk, -120);
        assert_eq!(desk.menu().items().next().map(|(index, _)| index), Some(4));
        // While searching, by one result.
        desk.type_keysyms("app");
        wheel(&mut desk, 120);
        assert_eq!(desk.menu().items().next().map(|(index, _)| index), Some(1));
    }

    #[test]
    fn a_touchpad_scrolls_the_start_menu_a_row_per_forty_pixels() {
        let mut desk = desk_with_many_apps();
        desk.open_menu();
        let body = desk.menu().body;
        let (x, y) = Desk::point(body.x() + 10, body.y() + 10);
        let first = |desk: &Desk| desk.menu().items().next().map(|(index, _)| index);
        let scroll = |desk: &mut Desk, dy| {
            desk.input(&InputEvent::Wheel {
                x,
                y,
                dx: 0,
                dy,
                continuous: true,
            })
        };
        for _ in 0..3 {
            scroll(&mut desk, 13);
        }
        assert_eq!(first(&desk), Some(0), "39 pixels are short of a row");
        scroll(&mut desk, 1);
        assert_eq!(first(&desk), Some(4), "the 40th scrolls one");
        // Turning back starts afresh, with nothing carried.
        scroll(&mut desk, -39);
        assert_eq!(first(&desk), Some(4));
        scroll(&mut desk, -81);
        assert_eq!(first(&desk), Some(0));
    }

    /// A desk offering twenty apps, all matching `a`.
    fn desk_with_many_apps() -> Desk {
        let mut desk = Desk::new(Theme::default());
        desk.wm.set_apps(
            (0..20)
                .map(|index| {
                    entry(
                        &format!("app{index:02}"),
                        &format!("App {index:02}"),
                        None,
                        false,
                    )
                })
                .collect(),
        );
        desk
    }

    /// Whether every rectangle in `damage` lies within `area`.
    fn all_within(damage: &[Rect], area: Rect) -> bool {
        damage
            .iter()
            .all(|rect| rect.intersect(area) == Some(*rect))
    }

    #[test]
    fn hovering_from_tile_to_tile_redraws_only_those_tiles() {
        let mut desk = desk_with_apps(Theme::default());
        desk.open_menu();
        let (x, y) = desk.item(1);
        desk.move_to(x, y);
        desk.wm.take_damage();

        let (x, y) = desk.item(2);
        desk.move_to(x, y);
        let menu = desk.menu();
        let tiles = menu
            .item(1)
            .expect("shown")
            .union(menu.item(2).expect("shown"));
        let damage = desk.wm.take_damage();
        assert_ne!(damage, [], "the tiles are redrawn");
        assert!(all_within(&damage, tiles), "{damage:?} beyond {tiles:?}");
        let launcher = desk.wm.taskbar_layout().expect("taskbar").launcher;
        assert!(
            damage
                .iter()
                .all(|rect| rect.intersect(launcher).is_none()
                    && rect.intersect(menu.search).is_none()),
            "{damage:?}"
        );

        // The same tile again, or off the tiles on the card: nothing, then
        // only the tile left.
        desk.move_to(x + 1, y);
        assert_eq!(desk.wm.take_damage(), []);
        desk.move_to(menu.search.x() + 2, menu.search.y() + 2);
        assert!(all_within(
            &desk.wm.take_damage(),
            menu.item(2).expect("shown")
        ));
    }

    #[test]
    fn arrows_redraw_the_two_tiles_and_scroll_redraws_the_body() {
        let mut desk = desk_with_many_apps();
        desk.open_menu();
        desk.tap("ArrowRight");
        desk.wm.take_damage();
        desk.tap("ArrowRight");
        let menu = desk.menu();
        let tiles = menu
            .item(0)
            .expect("shown")
            .union(menu.item(1).expect("shown"));
        let damage = desk.wm.take_damage();
        assert_ne!(damage, [], "something is redrawn");
        assert!(all_within(&damage, tiles), "{damage:?}");

        // Past the last row shown, the body scrolls and only it redraws.
        for _ in 0..3 {
            desk.tap("ArrowDown");
        }
        let damage = desk.wm.take_damage();
        assert!(all_within(&damage, menu.body), "{damage:?}");
    }

    #[test]
    fn typing_redraws_the_card_alone_at_one_size() {
        let mut desk = desk_with_many_apps();
        desk.open_menu();
        desk.wm.take_damage();
        let menu = desk.menu();
        desk.type_keysyms("a");
        let damage = desk.wm.take_damage();
        assert_ne!(damage, [], "something is redrawn");
        assert!(all_within(&damage, menu.card), "{damage:?}");

        desk.type_keysyms("pp 05");
        assert_eq!(desk.matches(), ["App 05"]);
        assert_eq!(desk.menu().card, menu.card);
        assert!(all_within(&desk.wm.take_damage(), menu.card));
    }

    #[test]
    fn keys_that_change_nothing_redraw_nothing() {
        let mut desk = desk_with_apps(Theme::default());
        desk.open_menu();
        desk.wm.take_damage();
        assert_eq!(desk.tap("Backspace"), None);
        assert_eq!(desk.wm.take_damage(), [], "backspace on an empty search");

        desk.type_keysyms("sum");
        assert_eq!(desk.matches(), ["Calculator"]);
        desk.wm.take_damage();
        for code in ["ArrowDown", "ArrowUp", "ArrowLeft", "Tab"] {
            desk.tap(code);
            assert_eq!(desk.wm.take_damage(), [], "{code} with one match");
        }

        desk.type_keysyms(&"x".repeat(MAX_QUERY_CHARS));
        desk.wm.take_damage();
        desk.type_keysyms("y");
        assert_eq!(desk.wm.take_damage(), [], "typing past the longest search");
        assert_eq!(
            desk.wm.launcher_menu().expect("open").query.chars().count(),
            MAX_QUERY_CHARS
        );
    }

    #[test]
    fn an_agent_types_punctuation_into_the_search() {
        let mut desk = desk_with_apps(Theme::default());
        desk.wm.set_apps(vec![
            entry("gimp", "GIMP-2.10", None, false),
            entry("tool", "my_tool", Some("Runs ./bin/x"), false),
        ]);
        desk.open_menu();
        for code in ["Minus", "Digit2", "Period"] {
            desk.tap(code);
        }
        assert_eq!(desk.wm.launcher_menu().expect("open").query, "-2.");
        assert_eq!(desk.matches(), ["GIMP-2.10"]);
        for _ in 0..3 {
            desk.tap("Backspace");
        }
        desk.key("ShiftLeft", true);
        desk.tap("Minus");
        desk.key("ShiftLeft", false);
        assert_eq!(desk.matches(), ["my_tool"]);
        desk.tap("Backspace");
        desk.tap("Period");
        desk.tap("Slash");
        assert_eq!(desk.wm.launcher_menu().expect("open").query, "./");
        assert_eq!(desk.matches(), ["my_tool"]);
    }

    #[test]
    fn opening_the_menu_closes_the_switcher() {
        let mut desk = desk_with_apps(Theme::default());
        desk.wm.add_window("A");
        desk.wm.add_window("B");
        desk.key("AltLeft", true);
        desk.key("Tab", true);
        let (card, _) = desk.wm.switcher_layout().expect("the switcher is open");
        desk.wm.take_damage();

        let (x, y) = desk.launcher();
        desk.click(x, y);
        assert!(desk.wm.launcher_menu().is_some());
        assert_eq!(desk.wm.switcher(), None, "only one of them is open");
        let outset = card.outset(SHADOW_EXTENT);
        assert!(
            desk.wm
                .take_damage()
                .iter()
                .any(|rect| rect.intersect(outset) == Some(outset)),
            "where the switcher was is redrawn"
        );
        let focused = desk.wm.focused();
        desk.key("AltLeft", false);
        assert_eq!(desk.wm.focused(), focused, "releasing Alt switches nothing");
    }

    #[test]
    fn alt_tab_cycles_most_recent_first_commits_on_alt_release_and_escape_cancels() {
        let mut desk = Desk::new(Theme::default());
        let a = desk.wm.add_window("A");
        let b = desk.wm.add_window("B");
        let c = desk.wm.add_window("C");

        desk.key("AltLeft", true);
        assert_eq!(desk.key("Tab", true), None);
        assert_eq!(
            desk.wm.switcher().map(|s| s.order.clone()),
            Some(vec![c, b, a])
        );
        desk.key("Tab", true);
        desk.key("AltLeft", false);
        assert_eq!(desk.wm.switcher(), None);
        assert_eq!(desk.wm.focused(), Some(a));

        // Shift goes backwards, to the least recently used: B.
        desk.key("AltLeft", true);
        desk.key("ShiftLeft", true);
        desk.key("Tab", true);
        desk.key("ShiftLeft", false);
        desk.key("AltLeft", false);
        assert_eq!(desk.wm.focused(), Some(b));

        desk.key("AltLeft", true);
        desk.key("Tab", true);
        desk.key("Escape", true);
        desk.key("AltLeft", false);
        assert_eq!(desk.wm.focused(), Some(b));

        desk.key("AltLeft", true);
        assert_eq!(desk.key("F4", true), Some(ShellAction::Close(b)));
        desk.key("AltLeft", false);
    }

    /// The window's frame as drawn after a tick at `at`.
    fn frame_at(desk: &mut Desk, id: WindowId, at: Instant) -> Rect {
        desk.wm.tick(at);
        desk.wm.frame_rect(desk.wm.window(id).expect("window"))
    }

    #[test]
    fn maximizing_glides_the_frame_and_a_drag_settles_it_at_once() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("App");
        desk.wm.finish_animations();
        let floating = desk.rect(id);
        let work = desk.wm.work_area();
        desk.key("MetaLeft", true);
        desk.key("ArrowUp", true);
        desk.key("MetaLeft", false);
        assert_eq!(desk.rect(id), work, "it is maximized at once");
        let window = desk.wm.window(id).expect("window");
        assert_eq!(desk.wm.frame_rect(window), work, "drawn settled untimed");
        desk.wm.take_damage();

        let start = Instant::now();
        assert_eq!(
            frame_at(&mut desk, id, start),
            floating,
            "from where it was"
        );
        let midway = frame_at(&mut desk, id, start + NORMAL / 2);
        assert!(
            midway.x() < floating.x() && midway.x() > work.x(),
            "{midway:?}"
        );
        assert!(midway.width() > floating.width() && midway.width() < work.width());
        let all = desk.wm.take_damage();
        assert!(
            all.iter()
                .any(|rect| rect.contains(floating.x(), floating.y())
                    && rect.contains(work.right() - 1, work.bottom() - 1)),
            "{all:?}"
        );
        assert_eq!(frame_at(&mut desk, id, start + NORMAL), work);
        assert!(!desk.wm.has_active_animations());
        assert!(!desk.wm.take_damage().is_empty(), "its last frame is drawn");
        desk.wm.tick(start + NORMAL);
        assert_eq!(desk.wm.take_damage(), [], "then nothing");

        // Restored mid-glide, a drag follows the pointer exactly at once.
        desk.key("MetaLeft", true);
        desk.key("ArrowDown", true);
        desk.key("MetaLeft", false);
        let later = start + Duration::from_secs(1);
        desk.wm.tick(later);
        assert_ne!(frame_at(&mut desk, id, later + NORMAL / 2), floating);
        let grab = titlebar(floating);
        desk.drag(grab, (grab.0 + 30, grab.1 + 30));
        let window = desk.wm.window(id).expect("window");
        assert_eq!(desk.wm.frame_rect(window), window.rect());
        assert_eq!(window.rect().x(), floating.x() + 30);

        // A screenshot settles a glide.
        desk.key("MetaLeft", true);
        desk.key("ArrowRight", true);
        desk.key("MetaLeft", false);
        desk.wm.tick(later + NORMAL);
        desk.wm.finish_animations();
        let window = desk.wm.window(id).expect("window");
        assert_eq!(desk.wm.frame_rect(window), window.rect());
    }

    #[test]
    fn a_closed_window_fades_out_where_it_was_then_is_gone() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("App");
        desk.wm.finish_animations();
        let rect = desk.rect(id);
        desk.wm.take_damage();
        assert!(desk.wm.remove_window(id));
        assert!(desk.wm.window(id).is_none());
        assert_eq!(desk.wm.focused(), None);
        let (x, y) = (rect.x() + 100, rect.y() + 100);
        assert_eq!(desk.wm.client_at(x, y), None, "nothing sees it");

        let start = Instant::now();
        assert!(desk.wm.tick(start));
        let motion = |desk: &Desk| {
            let closing: Vec<&Window> = desk.wm.drawn_windows().collect();
            assert_eq!(closing.len(), 1);
            assert!(desk.wm.is_drawn_focused(closing[0]), "drawn as it was");
            desk.wm.window_motion(closing[0])
        };
        assert!(motion(&desk).opacity > 0.99);
        desk.wm.take_damage();
        desk.wm.tick(start + FAST / 2);
        let midway = motion(&desk);
        assert!(midway.opacity > 0.0 && midway.opacity < 1.0, "{midway:?}");
        assert!(midway.scale < 1.0 && midway.scale > CLOSE_SCALE);
        assert!(
            desk.wm
                .take_damage()
                .iter()
                .any(|area| area.contains(rect.x(), rect.y()))
        );
        desk.wm.tick(start + FAST);
        assert_eq!(desk.wm.drawn_windows().count(), 0);

        // A screenshot shows it gone at once.
        let id = desk.wm.add_window("App");
        desk.wm.finish_animations();
        desk.wm.remove_window(id);
        desk.wm.finish_animations();
        assert_eq!(desk.wm.drawn_windows().count(), 0);
    }

    #[test]
    fn the_snap_preview_fades_in_and_out_and_the_window_glides_into_it() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("Browser");
        desk.wm.finish_animations();
        let grab = titlebar(desk.rect(id));
        desk.down(grab.0, grab.1);
        desk.move_to(grab.0 - 40, grab.1);
        desk.move_to(0, grab.1);
        let preview = desk.wm.snap_preview().expect("snap preview");
        let start = Instant::now();
        desk.wm.tick(start);
        let opacity = |desk: &Desk| desk.wm.drawn_snap_preview().map(|(_, opacity)| opacity);
        desk.wm.tick(start + FAST / 2);
        let midway = opacity(&desk).expect("fading in");
        assert!(midway > 0.0 && midway < 1.0, "{midway}");
        desk.wm.tick(start + FAST);
        assert_eq!(desk.wm.drawn_snap_preview(), Some((preview, 1.0)));

        let dragged = desk.rect(id);
        desk.up(0, grab.1);
        assert_eq!(desk.rect(id), preview);
        let later = start + Duration::from_secs(1);
        assert_eq!(frame_at(&mut desk, id, later), dragged);
        desk.wm.tick(later + FAST / 2);
        let (rect, fading) = desk.wm.drawn_snap_preview().expect("fading out");
        assert_eq!(rect, preview, "where it was");
        assert!(fading > 0.0 && fading < 1.0);
        desk.wm.tick(later + NORMAL);
        assert_eq!(desk.wm.drawn_snap_preview(), None);
        assert_eq!(frame_at(&mut desk, id, later + NORMAL), preview);
    }

    #[test]
    fn the_switcher_fades_and_dismissing_it_redraws_only_it() {
        let mut desk = Desk::new(Theme::default());
        let a = desk.wm.add_window("A");
        desk.wm.add_window("B");
        desk.wm.finish_animations();
        let start = Instant::now();
        desk.wm.tick(start);
        desk.key("AltLeft", true);
        desk.key("Tab", true);
        let (card, _) = desk.wm.switcher_layout().expect("open");
        desk.wm.tick(start);
        desk.wm.tick(start + FAST / 2);
        let midway = desk.wm.switcher_opacity();
        assert!(midway > 0.0 && midway < 1.0, "{midway}");
        desk.wm.tick(start + FAST);
        desk.wm.take_damage();

        desk.key("AltLeft", false);
        assert_eq!(desk.wm.focused(), Some(a));
        assert_eq!(desk.wm.switcher(), None);
        let screen = Rect::new_clamped(0, 0, i32::from(WIDTH), i32::from(HEIGHT));
        let damage = desk.wm.take_damage();
        assert!(!damage.contains(&screen), "{damage:?}");
        assert!(damage.iter().any(|rect| rect.contains(card.x(), card.y())));
        let later = start + Duration::from_secs(1);
        desk.wm.tick(later);
        assert!(desk.wm.drawn_switcher().is_some(), "it fades out");
        desk.wm.tick(later + FAST / 2);
        let fading = desk.wm.switcher_opacity();
        assert!(fading > 0.0 && fading < 1.0, "{fading}");
        desk.wm.tick(later + FAST);
        assert!(desk.wm.drawn_switcher().is_none());
        let settled = later + Duration::from_secs(1);
        desk.wm.tick(settled);
        desk.wm.take_damage();
        desk.wm.tick(settled);
        assert_eq!(desk.wm.take_damage(), [], "then nothing");
    }

    #[test]
    fn a_taskbar_button_acts_on_release_over_it_and_slid_off_is_let_go() {
        let mut desk = Desk::new(Theme::default());
        let a = desk.wm.add_window("A");
        let b = desk.wm.add_window("B");
        let pill = |desk: &Desk| {
            let layout = desk.wm.taskbar_layout().expect("taskbar");
            let (_, rect) = layout
                .pills
                .into_iter()
                .find(|&(id, _)| id == a)
                .expect("pill");
            (rect.x() + rect.width() / 2, rect.y() + rect.height() / 2)
        };
        let (x, y) = pill(&desk);
        desk.down(x, y);
        assert_eq!(desk.wm.pressed_pill(), Some(a));
        assert_eq!(desk.wm.focused(), Some(b), "not on the press");
        desk.move_to(x, y - 200);
        assert_eq!(desk.wm.pressed_pill(), None, "off it, it looks let go");
        desk.wm.take_damage();
        desk.move_to(x, y);
        assert_eq!(desk.wm.pressed_pill(), Some(a), "back on it, pressed");
        assert!(desk.wm.take_damage().iter().any(|rect| rect.contains(x, y)));
        desk.move_to(x, y - 200);
        desk.up(x, y - 200);
        assert_eq!(desk.wm.pressed_pill(), None);
        assert_eq!(desk.wm.focused(), Some(b), "slid off, it is let go");
        desk.click(x, y);
        assert_eq!(desk.wm.focused(), Some(a));
    }

    #[test]
    fn the_cursor_shows_what_the_pointer_can_do() {
        let mut desk = desk_with_apps(Theme::default());
        let id = desk.wm.add_window("App");
        desk.wm.finish_animations();
        let rect = desk.rect(id);
        let layout = desk.wm.taskbar_layout().expect("taskbar");
        let center = |rect: Rect| (rect.x() + rect.width() / 2, rect.y() + rect.height() / 2);
        let cursor_at = |desk: &mut Desk, (x, y): (i32, i32)| {
            desk.move_to(x, y);
            desk.wm.cursor()
        };
        assert_eq!(cursor_at(&mut desk, center(layout.launcher)), "pointer");
        assert_eq!(cursor_at(&mut desk, center(layout.pills[0].1)), "pointer");
        let (_, close) = desk
            .wm
            .title_buttons(rect)
            .expect("buttons")
            .into_iter()
            .find(|&(button, _)| button == TitleButton::Close)
            .expect("close");
        assert_eq!(cursor_at(&mut desk, center(close)), "pointer");
        let grab = (rect.x() + 200, rect.y() + TITLEBAR_HEIGHT / 2);
        assert_eq!(cursor_at(&mut desk, grab), "default");
        desk.down(grab.0, grab.1);
        desk.move_to(grab.0 + 40, grab.1 + 40);
        assert_eq!(desk.wm.cursor(), "grabbing");
        desk.up(grab.0 + 40, grab.1 + 40);
        assert_eq!(desk.wm.cursor(), "default");

        desk.open_menu();
        let menu = desk.menu();
        assert_eq!(cursor_at(&mut desk, center(menu.search)), "text");
        let item = desk.item(1);
        assert_eq!(cursor_at(&mut desk, item), "pointer");
    }

    #[test]
    fn logo_arrows_snap_maximize_restore_and_minimize() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("App");
        let floating = desk.rect(id);

        desk.key("MetaLeft", true);
        desk.key("ArrowLeft", true);
        assert_eq!(desk.placement(id), Placement::SnappedLeft);
        desk.key("ArrowRight", true);
        assert_eq!(desk.placement(id), Placement::Normal);
        assert_eq!(desk.rect(id), floating);
        desk.key("ArrowRight", true);
        assert_eq!(desk.placement(id), Placement::SnappedRight);
        desk.key("ArrowUp", true);
        assert_eq!(desk.placement(id), Placement::Maximized);
        desk.key("ArrowDown", true);
        assert_eq!(desk.placement(id), Placement::Normal);
        desk.key("ArrowDown", true);
        assert!(desk.wm.window(id).expect("window").is_minimized());
    }

    #[test]
    fn client_input_is_forwarded_in_client_coordinates_and_grabbed_until_release() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("App");
        let client = desk.wm.client_rect(desk.wm.window(id).expect("window"));
        let action = desk.down(client.x() + 10, client.y() + 20);
        assert_eq!(
            action,
            Some(ShellAction::Pointer {
                window: id,
                x: 10,
                y: 20
            })
        );
        // Outside the window, the app still gets the pointer until release.
        let action = desk.move_to(client.right() + 50, client.y() + 5);
        assert_eq!(
            action,
            Some(ShellAction::Pointer {
                window: id,
                x: client.width() + 50,
                y: 5
            })
        );
        desk.up(client.right() + 50, client.y() + 5);
        assert_eq!(desk.move_to(client.right() + 50, client.y() + 5), None);
        assert_eq!(
            desk.key("KeyA", true),
            Some(ShellAction::Key { window: id })
        );
    }

    #[test]
    fn borderless_chrome_is_one_full_bleed_window() {
        let theme = Theme::Config(Box::new(ThemeConfig {
            chrome: Some(WindowChrome::Borderless),
            ..ThemeConfig::default()
        }));
        let mut desk = Desk::new(theme);
        let first = desk.wm.add_window("Background");
        let id = desk.wm.add_window("Kiosk");
        let window = desk.wm.window(id).expect("window");
        let screen = Rect::new_clamped(0, 0, i32::from(WIDTH), i32::from(HEIGHT));
        assert_eq!(window.rect(), screen);
        assert_eq!(desk.wm.client_rect(window), screen);
        assert!(desk.wm.taskbar_layout().is_none());
        assert_eq!(
            desk.wm
                .visible_windows()
                .map(Window::id)
                .collect::<Vec<_>>(),
            vec![id]
        );
        assert_eq!(
            desk.down(5, 5),
            Some(ShellAction::Pointer {
                window: id,
                x: 5,
                y: 5
            })
        );
        desk.up(5, 5);
        // Shortcuts belong to the app.
        desk.key("AltLeft", true);
        assert_eq!(desk.key("Tab", true), Some(ShellAction::Key { window: id }));
        assert!(desk.wm.switcher().is_none());
        desk.key("AltLeft", false);

        // Back to windowed: the floating frames come back.
        desk.wm.set_theme(Theme::Config(Box::default()));
        assert_ne!(desk.rect(first), screen);
        assert!(desk.wm.taskbar_layout().is_some());
    }

    #[test]
    fn the_taskbar_moves_with_the_theme_and_maximized_windows_refit() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("App");
        desk.key("MetaLeft", true);
        desk.key("ArrowUp", true);
        desk.wm.set_theme(Theme::Config(Box::new(ThemeConfig {
            taskbar: Some(TaskbarPosition::Top),
            ..ThemeConfig::default()
        })));
        assert_eq!(desk.rect(id).y(), BAR.height);
        assert_eq!(desk.wm.taskbar_layout().expect("taskbar").bar.y(), 0);

        desk.wm.resize_viewport(800, 600);
        assert_eq!(
            desk.rect(id),
            Rect::new_clamped(0, BAR.height, 800, 600 - BAR.height)
        );
    }

    #[test]
    fn a_scheme_flip_keeps_the_configured_palettes() {
        let mut desk = Desk::new(Theme::Config(Box::new(ThemeConfig {
            mode: Some(ColorScheme::Light),
            dark: Some(ThemePalette {
                wallpaper: Some(hotseat_proto::Wallpaper::Preset(
                    hotseat_proto::WallpaperPreset::Dunes,
                )),
                ..ThemePalette::default()
            }),
            ..ThemeConfig::default()
        })));
        desk.wm.take_damage();
        desk.wm.set_theme(Theme::Mode(ColorScheme::Dark));
        assert_eq!(desk.wm.style().scheme, ColorScheme::Dark);
        assert_eq!(
            desk.wm.style().wallpaper,
            hotseat_proto::Wallpaper::Preset(hotseat_proto::WallpaperPreset::Dunes)
        );
        assert_ne!(desk.wm.take_damage(), []);
    }

    #[test]
    fn an_idle_desktop_has_no_damage_and_commits_damage_exactly() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("App");
        assert_ne!(desk.wm.take_damage(), []);
        assert_eq!(desk.wm.take_damage(), []);

        // Moving over the desktop or inside the client changes nothing.
        desk.move_to(1200, 700);
        let client = desk.wm.client_rect(desk.wm.window(id).expect("window"));
        desk.move_to(client.x() + 40, client.y() + 40);
        desk.wm.set_mode(SeatMode::Agent);
        desk.wm.set_clock("", "", 0);
        assert_eq!(desk.wm.take_damage(), []);

        let buffer = Pixmap::new(
            u32::try_from(client.width()).expect("width"),
            u32::try_from(client.height()).expect("height"),
        )
        .expect("buffer");
        desk.wm.commit_client_buffer(id, buffer.clone(), &[]);
        assert_eq!(desk.wm.take_damage(), vec![client]);

        let changed = Rect::new_clamped(5, 6, 30, 20);
        desk.wm.commit_client_buffer(id, buffer, &[changed]);
        assert_eq!(
            desk.wm.take_damage(),
            vec![changed.translate(client.x(), client.y())]
        );
        assert_eq!(desk.wm.take_damage(), []);

        desk.wm.set_mode(SeatMode::Human);
        assert_eq!(desk.wm.take_damage(), [], "the mode shows nowhere");
    }

    #[test]
    fn titles_and_the_clock_are_cut_to_a_label() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("x".repeat(10_000));
        assert_eq!(desk.wm.window(id).expect("window").title().len(), 256);
        desk.wm.set_title(id, "\u{e9}".repeat(10_000));
        assert_eq!(desk.wm.window(id).expect("window").title().len(), 256);
        desk.wm.set_clock("9".repeat(10_000), "9".repeat(10_000), 0);
        assert_eq!(desk.wm.clock().len(), 256);
    }

    #[test]
    fn closing_a_window_clears_what_pointed_at_it() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("Only");
        let rect = desk.rect(id);
        desk.move_to(rect.right() + 2, rect.y() + 200);
        assert_eq!(desk.wm.cursor(), "ew-resize");
        desk.key("AltLeft", true);
        desk.key("Tab", true);
        assert!(desk.wm.switcher().is_some());

        assert!(desk.wm.remove_window(id));
        assert_eq!(desk.wm.switcher(), None);
        assert_eq!(desk.wm.cursor(), DEFAULT_CURSOR);
        desk.key("AltLeft", false);

        let id = desk.wm.add_window("Next");
        let [(_, minimize), ..] = desk.wm.title_buttons(desk.rect(id)).expect("buttons");
        desk.move_to(minimize.x() + 5, minimize.y() + 5);
        desk.wm.take_damage();
        assert!(desk.wm.remove_window(id));
        assert_eq!(desk.wm.hover(), None);
        assert!(
            desk.wm
                .take_damage()
                .iter()
                .any(|damaged| damaged.intersect(minimize) == Some(minimize))
        );
    }

    #[test]
    fn going_borderless_ends_the_switcher_and_drags() {
        let mut desk = Desk::new(Theme::default());
        desk.wm.add_window("One");
        let id = desk.wm.add_window("Two");
        desk.key("AltLeft", true);
        desk.key("Tab", true);
        let grab = titlebar(desk.rect(id));
        desk.down(grab.0, grab.1);
        desk.move_to(0, grab.1);
        assert!(desk.wm.snap_preview().is_some());

        desk.wm.set_theme(Theme::Config(Box::new(ThemeConfig {
            chrome: Some(WindowChrome::Borderless),
            ..ThemeConfig::default()
        })));
        assert_eq!(desk.wm.switcher(), None);
        assert_eq!(desk.wm.snap_preview(), None);
        assert_eq!(desk.wm.hover(), None);
        desk.move_to(400, 300);
        desk.up(400, 300);
        let screen = Rect::new_clamped(0, 0, i32::from(WIDTH), i32::from(HEIGHT));
        assert_eq!(desk.rect(id), screen);
        assert_eq!(desk.wm.switcher(), None);
    }

    #[test]
    fn minimizing_the_dragged_window_ends_the_drag() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("App");
        let grab = titlebar(desk.rect(id));
        desk.down(grab.0, grab.1);
        desk.move_to(0, grab.1);
        assert!(desk.wm.snap_preview().is_some());
        let dragged = desk.rect(id);

        desk.key("MetaLeft", true);
        desk.key("ArrowDown", true);
        desk.key("MetaLeft", false);
        assert!(desk.wm.window(id).expect("window").is_minimized());
        assert_eq!(desk.wm.snap_preview(), None);
        desk.move_to(600, 300);
        desk.up(600, 300);
        assert_eq!(desk.rect(id), dragged);
        assert_eq!(desk.placement(id), Placement::Normal);
    }

    #[test]
    fn apps_see_a_key_release_only_when_they_saw_its_press() {
        let mut desk = Desk::new(Theme::default());
        let a = desk.wm.add_window("A");
        let b = desk.wm.add_window("B");
        let key_b = Some(ShellAction::Key { window: b });

        // Escape cancels switcher; repeat AltLeft during switcher keeps B's press paired.
        assert_eq!(desk.key("AltLeft", true), key_b);
        assert_eq!(desk.key("Tab", true), None);
        assert_eq!(desk.key("AltLeft", true), None);
        assert_eq!(desk.key("Tab", false), None);
        assert_eq!(desk.key("Escape", true), None);
        assert_eq!(desk.key("Escape", false), None);
        assert_eq!(desk.key("AltLeft", false), key_b);

        // Committing Alt+Tab focuses A, while AltLeft's release still returns to B.
        assert_eq!(desk.key("AltLeft", true), key_b);
        assert_eq!(desk.key("Tab", true), None);
        assert_eq!(desk.key("AltLeft", false), key_b);
        assert_eq!(desk.wm.focused(), Some(a));

        // A later normal Tab press and release still pair cleanly after an unclosed shortcut Tab.
        let key_a = Some(ShellAction::Key { window: a });
        assert_eq!(desk.key("Tab", true), key_a);
        assert_eq!(desk.key("Tab", false), key_a);

        // Alt+F4 swallows F4 release; an unpaired KeyA release is dropped.
        assert_eq!(desk.key("AltLeft", true), key_a);
        assert_eq!(desk.key("F4", true), Some(ShellAction::Close(a)));
        assert_eq!(desk.key("F4", false), None);
        assert_eq!(desk.key("AltLeft", false), key_a);
        assert_eq!(desk.key("KeyA", false), None);
    }

    #[test]
    fn a_drag_is_never_the_first_click_of_a_double_click() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("App");
        let grab = titlebar(desk.rect(id));
        desk.down(grab.0, grab.1);
        desk.move_to(grab.0 + 100, grab.1);
        desk.move_to(grab.0, grab.1);
        desk.up(grab.0, grab.1);
        desk.click(grab.0, grab.1);
        assert_eq!(desk.placement(id), Placement::Normal);
    }

    #[test]
    fn a_screen_too_small_for_a_titlebar_keeps_it_on_top() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("App");
        desk.wm.resize_viewport(300, 60);
        assert_eq!(desk.rect(id).y(), 0);
    }

    #[test]
    fn a_held_key_repeats_and_releases_into_the_window_that_saw_its_press() {
        let mut desk = Desk::new(Theme::default());
        let a = desk.wm.add_window("A");
        let b = desk.wm.add_window("B");
        let (key_a, key_b) = (
            Some(ShellAction::Key { window: a }),
            Some(ShellAction::Key { window: b }),
        );

        assert_eq!(desk.key("KeyX", true), key_b);
        // Focus A by its titlebar, above B's frame.
        desk.click(500, 60);
        assert_eq!(desk.wm.focused(), Some(a));
        assert_eq!(desk.key("KeyX", true), key_b);
        assert_eq!(desk.key("KeyX", false), key_b);
        assert_eq!(desk.key("KeyX", true), key_a);

        // A closed window's held keys start afresh in the focused one.
        assert!(desk.wm.remove_window(a));
        assert_eq!(desk.key("KeyX", true), key_b);
        assert_eq!(desk.key("KeyX", false), key_b);
    }

    #[test]
    fn every_button_an_app_saw_pressed_is_released_to_it() {
        let mut desk = Desk::new(Theme::default());
        let a = desk.wm.add_window("A");
        let b = desk.wm.add_window("B");
        // B's client area, the strip of A's left of B, and bare desktop.
        let (rect_a, rect_b) = (desk.rect(a), desk.rect(b));
        let over_b = (
            rect_b.x() + rect_b.width() / 2,
            rect_b.y() + rect_b.height() / 2,
        );
        let over_a = (
            rect_a.x() + CASCADE_STEP / 2,
            rect_a.y() + rect_a.height() / 2,
        );
        let desktop = (4, 4);
        assert!(!rect_a.contains(desktop.0, desktop.1) && !rect_b.contains(desktop.0, desktop.1));
        assert_eq!(
            desk.move_to(over_a.0, over_a.1),
            Some(desk.to_app(a, over_a.0, over_a.1))
        );

        for (button, away) in [(MouseButton::Right, over_a), (MouseButton::Middle, desktop)] {
            assert_eq!(
                desk.press(over_b.0, over_b.1, button),
                Some(desk.to_app(b, over_b.0, over_b.1))
            );
            assert_eq!(
                desk.move_to(desktop.0, desktop.1),
                Some(desk.to_app(b, desktop.0, desktop.1))
            );
            assert_eq!(
                desk.release(away.0, away.1, button),
                Some(desk.to_app(b, away.0, away.1))
            );
            assert_eq!(desk.move_to(desktop.0, desktop.1), None);
        }

        // A chord: the app that got the first press gets every press and
        // release until the last button is up.
        assert_eq!(
            desk.down(over_b.0, over_b.1),
            Some(desk.to_app(b, over_b.0, over_b.1))
        );
        assert_eq!(
            desk.press(over_a.0, over_a.1, MouseButton::Right),
            Some(desk.to_app(b, over_a.0, over_a.1))
        );
        assert_eq!(desk.wm.focused(), Some(b));
        assert_eq!(
            desk.release(over_a.0, over_a.1, MouseButton::Right),
            Some(desk.to_app(b, over_a.0, over_a.1))
        );
        assert_eq!(
            desk.move_to(desktop.0, desktop.1),
            Some(desk.to_app(b, desktop.0, desktop.1))
        );
        assert_eq!(
            desk.up(desktop.0, desktop.1),
            Some(desk.to_app(b, desktop.0, desktop.1))
        );
        assert_eq!(desk.move_to(desktop.0, desktop.1), None);

        // A press no app saw sends its release to none.
        assert_eq!(desk.press(desktop.0, desktop.1, MouseButton::Right), None);
        assert_eq!(desk.release(over_b.0, over_b.1, MouseButton::Right), None);

        // Other buttons do nothing while the titlebar is held.
        let grab = titlebar(desk.rect(b));
        desk.down(grab.0, grab.1);
        assert_eq!(desk.press(grab.0, grab.1, MouseButton::Right), None);
        assert_eq!(desk.release(over_b.0, over_b.1, MouseButton::Right), None);
        assert_eq!(desk.up(grab.0, grab.1), None);
        assert_eq!(
            desk.move_to(over_b.0, over_b.1),
            Some(desk.to_app(b, over_b.0, over_b.1))
        );
    }

    #[test]
    fn a_modifier_stays_held_until_both_its_keys_are_up() {
        let mut desk = Desk::new(Theme::default());
        let a = desk.wm.add_window("A");
        desk.wm.add_window("B");
        desk.wm.add_window("C");

        // Releasing one Alt neither ends Alt nor commits the switcher.
        desk.key("AltLeft", true);
        desk.key("AltRight", true);
        desk.key("AltRight", false);
        desk.key("Tab", true);
        assert!(desk.wm.switcher().is_some());
        desk.key("AltRight", true);
        desk.key("AltLeft", false);
        assert!(desk.wm.switcher().is_some());

        // With one Shift still down, Tab still goes backwards: B, C, A.
        desk.key("ShiftLeft", true);
        desk.key("ShiftRight", true);
        desk.key("ShiftLeft", false);
        desk.key("Tab", true);
        desk.key("Tab", true);
        desk.key("ShiftRight", false);
        desk.key("AltRight", false);
        assert_eq!(desk.wm.switcher(), None);
        assert_eq!(desk.wm.focused(), Some(a));

        desk.key("MetaLeft", true);
        desk.key("MetaRight", true);
        desk.key("MetaLeft", false);
        desk.key("ArrowUp", true);
        assert_eq!(desk.placement(a), Placement::Maximized);
    }

    #[test]
    fn a_window_refitted_by_a_new_one_repaints_where_it_was() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("Wide");
        let start = desk.rect(id);
        // Wider than the screen, then dragged partly off its left edge.
        desk.drag(
            (start.right() - 1, start.y() + 200),
            (2000, start.y() + 200),
        );
        let grab = titlebar(desk.rect(id));
        desk.drag(grab, (grab.0 - 600, grab.1));
        let before = desk.rect(id);
        assert!(before.x() < 0 && before.width() > i32::from(WIDTH));
        desk.wm.take_damage();

        desk.wm.add_window("New");
        let after = desk.rect(id);
        assert!(after.right() < before.right());
        let exposed = Rect::new_clamped(
            after.right() + SHADOW_EXTENT,
            before.y(),
            i32::from(WIDTH) - after.right() - SHADOW_EXTENT,
            before.height(),
        );
        assert!(
            desk.wm
                .take_damage()
                .iter()
                .any(|damaged| damaged.intersect(exposed) == Some(exposed))
        );
    }

    #[test]
    fn start_menu_search_accepts_every_agent_typed_punctuation_mark() {
        let mut desk = Desk::new(Theme::default());
        desk.wm.set_apps(vec![AppEntry {
            id: "cpp".to_owned(),
            name: "C++ Studio".to_owned(),
            comment: Some("a+b@2.0".to_owned()),
            program: "cpp-studio".into(),
            args: Vec::new(),
            is_browser: false,
            icon: None,
            icon_name: None,
            ..AppEntry::default()
        }]);
        let launcher = desk.wm.taskbar_layout().expect("taskbar").launcher;
        desk.down(launcher.x() + 2, launcher.y() + 2);
        desk.up(launcher.x() + 2, launcher.y() + 2);
        for event in crate::wayland::keys::type_text("C++").expect("typeable") {
            desk.wm.handle_input(&event, desk.now);
        }
        assert_eq!(desk.wm.launcher_menu().expect("open").query, "C++");
        assert_eq!(desk.wm.launcher_menu().expect("open").matches.len(), 1);

        // Close and reopen to verify every printable ASCII punctuation mark
        // emitted by `type_text` reaches the Start menu query unchanged.
        desk.key("Escape", true);
        desk.down(launcher.x() + 2, launcher.y() + 2);
        desk.up(launcher.x() + 2, launcher.y() + 2);
        let all_punct = " !@#$%^&*()_+-=[]{}|;':\",.<>/?~`\\";
        for event in crate::wayland::keys::type_text(all_punct).expect("typeable") {
            desk.wm.handle_input(&event, desk.now);
        }
        assert_eq!(desk.wm.launcher_menu().expect("open").query, all_punct);
    }

    impl Desk {
        /// The taskbar's buttons, in its order.
        fn pills(&self) -> Vec<(WindowId, Rect)> {
            self.wm.taskbar_layout().expect("taskbar").pills
        }

        /// The windows' buttons where they are drawn now, in drawing
        /// order.
        fn drawn_pills(&self) -> Vec<(WindowId, Rect)> {
            let layout = self.wm.taskbar_layout().expect("taskbar");
            self.wm
                .drawn_tasks(&layout)
                .into_iter()
                .filter_map(|(task, rect)| match task {
                    Task::Windows(id) => Some((id, rect)),
                    Task::Pinned(_) => None,
                })
                .collect()
        }

        /// Where `id`'s button is drawn now.
        fn drawn_pill(&self, id: WindowId) -> Rect {
            self.drawn_pills()
                .into_iter()
                .find(|&(pill, _)| pill == id)
                .expect("drawn")
                .1
        }
    }

    #[test]
    fn a_short_press_clicks_a_taskbar_button_and_a_drag_reorders_it() {
        let mut desk = Desk::new(Theme::default());
        let [one, two, three] = ["One", "Two", "Six"].map(|title| desk.wm.add_window(title));
        let start = desk.now;
        desk.wm.tick(start);
        let start = start + Duration::from_secs(1);
        desk.wm.tick(start);
        let pills = desk.pills();
        let (slot_one, slot_two) = (pills[0].1, pills[1].1);
        let y = slot_one.y() + 4;

        // Less than the threshold sideways is still a click, on release.
        let x = slot_one.x() + 8;
        desk.down(x, y);
        desk.move_to(x + DRAG_THRESHOLD - 1, y + 3);
        assert_eq!(desk.wm.focused(), Some(three), "nothing yet");
        desk.up(x + DRAG_THRESHOLD - 1, y + 3);
        assert_eq!(desk.wm.focused(), Some(one));

        // Past it, the button follows the pointer, over the others, and
        // trades places with the one whose middle it passes.
        desk.down(x, y);
        let to = x + slot_two.x() + slot_two.width() / 2 - slot_one.width() / 2 - slot_one.x() + 1;
        desk.move_to(to, y);
        let order: Vec<WindowId> = desk.pills().iter().map(|&(id, _)| id).collect();
        assert_eq!(order, [two, one, three]);
        let drawn = desk.drawn_pills();
        assert_eq!(drawn.last().map(|&(id, _)| id), Some(one), "on top");
        assert_eq!(desk.drawn_pill(one).x(), to - 8, "under the pointer");
        assert_eq!(desk.drawn_pill(two), slot_one, "untimed, in place");

        // From the next tick, the one passed glides into its new place.
        desk.wm.tick(start);
        assert_eq!(desk.drawn_pill(two).x(), slot_two.x(), "from where it was");
        desk.wm.tick(start + PILL_GLIDE / 2);
        let midway = desk.drawn_pill(two).x();
        assert!(slot_one.x() < midway && midway < slot_two.x(), "{midway}");
        desk.wm.tick(start + PILL_GLIDE);
        assert_eq!(desk.drawn_pill(two), slot_one, "settled");

        // Let go, it settles into its place, and nothing was clicked.
        let start = start + Duration::from_secs(1);
        desk.up(to, y);
        assert_eq!(desk.wm.focused(), Some(one));
        assert!(!desk.wm.window(one).expect("window").is_minimized());
        let place = desk.pills()[1].1;
        desk.wm.tick(start);
        assert_eq!(desk.drawn_pill(one).x(), to - 8, "from where it was let go");
        assert!(desk.wm.has_active_animations());
        desk.wm.tick(start + PILL_SETTLE);
        assert_eq!(desk.drawn_pill(one), place);
        assert!(!desk.wm.tick(start + PILL_SETTLE), "at rest");
        desk.wm.take_damage();
        assert!(!desk.wm.tick(start + Duration::from_secs(1)));
        assert_eq!(desk.wm.take_damage(), []);
    }

    #[test]
    fn a_dragged_taskbar_button_stays_on_its_track() {
        let mut desk = Desk::new(Theme::default());
        let ids: Vec<WindowId> = (0..12)
            .map(|index| desk.wm.add_window(format!("Window number {index}")))
            .collect();
        let pills = desk.pills();
        assert!(pills.iter().all(|(_, pill)| pill.width() == TASK_BUTTON));
        let first = pills[0].1;
        let y = first.y() + 4;
        desk.down(first.x() + 8, y);
        desk.move_to(first.x() + 8 + TASK_BUTTON + BAR.gap + 1, y);
        assert_eq!(desk.pills()[0].0, ids[1]);
        assert_eq!(desk.pills()[1].0, ids[0]);
        // Dragged past either end, it stops at the track's.
        desk.move_to(1, y);
        assert_eq!(desk.drawn_pill(ids[0]).x(), first.x());
        assert_eq!(desk.pills()[0].0, ids[0], "back in front");
        let last = pills.last().expect("buttons").1;
        let far = i32::from(WIDTH) - 1;
        desk.move_to(far, y);
        assert_eq!(desk.drawn_pill(ids[0]).right(), last.right());
        assert_eq!(desk.pills().last().map(|&(id, _)| id), Some(ids[0]));
        desk.up(far, y);
        assert_eq!(desk.wm.focused(), ids.last().copied(), "not a click");
    }

    /// Windows of one app share its button, marked as a stack; a click on
    /// it shows the next of them, or the topmost while none has the
    /// focus. A lone window's button shows it, then minimizes it, and a
    /// pinned app with none open starts, its icon hopping once.
    #[test]
    fn an_apps_windows_share_its_button_which_cycles_them_and_a_lone_one_toggles() {
        let mut desk = desk_with_apps(Theme::default());
        desk.wm.set_pinned_apps(vec!["calc".to_owned()]);
        let notes = desk.wm.add_window("Notes");
        desk.wm.set_app_id(notes, "editor");
        let todo = desk.wm.add_window("Todo");
        desk.wm.set_app_id(todo, "Editor");
        let lone = desk.wm.add_window("Untitled");
        let layout = desk.wm.taskbar_layout().expect("taskbar");
        let ids: Vec<WindowId> = layout.pills.iter().map(|&(id, _)| id).collect();
        assert_eq!(ids, [notes, lone], "one button for the editor's two");
        assert_eq!(desk.wm.task_windows(Task::Windows(notes)), [notes, todo]);
        assert_eq!(desk.wm.task_windows(Task::Windows(lone)), [lone]);
        assert_eq!(desk.wm.task_windows(Task::Pinned(0)), []);

        let editor = middle(layout.task(Task::Windows(notes)).expect("button"));
        desk.click(editor.0, editor.1);
        assert_eq!(desk.wm.focused(), Some(todo), "the topmost of them");
        desk.click(editor.0, editor.1);
        assert_eq!(desk.wm.focused(), Some(notes), "the next");
        desk.click(editor.0, editor.1);
        assert_eq!(desk.wm.focused(), Some(todo), "round again");

        let button = middle(layout.task(Task::Windows(lone)).expect("button"));
        desk.click(button.0, button.1);
        assert_eq!(desk.wm.focused(), Some(lone));
        desk.click(button.0, button.1);
        assert!(desk.wm.window(lone).expect("window").is_minimized());
        desk.click(button.0, button.1);
        assert!(!desk.wm.window(lone).expect("window").is_minimized());
        assert_eq!(desk.wm.focused(), Some(lone));

        let calc = middle(layout.task(Task::Pinned(0)).expect("Calculator"));
        assert!(launched("Calculator")(&desk.click(calc.0, calc.1)));
        let start = desk.now;
        desk.wm.tick(start);
        desk.wm.tick(start + Duration::from_millis(180));
        assert!(desk.wm.task_hop(Task::Pinned(0)) > 0.0, "it hops");
        while desk.wm.tick(start + Duration::from_secs(1)) {}
        assert!(desk.wm.task_hop(Task::Pinned(0)).abs() < f32::EPSILON);
    }

    /// Resting on a button with windows shows a moment later a thumbnail
    /// of each; sliding onto another button with windows shows its own at
    /// once. The pointer crosses onto the card, which stays; a click on a
    /// thumbnail shows its window and puts the card away, and one on its
    /// close button closes the window. Moving off puts it away.
    #[test]
    fn resting_on_a_taskbar_button_previews_its_windows() {
        let mut desk = desk_with_apps(Theme::default());
        let notes = desk.wm.add_window("Notes");
        desk.wm.set_app_id(notes, "editor");
        let todo = desk.wm.add_window("Todo");
        desk.wm.set_app_id(todo, "editor");
        let lone = desk.wm.add_window("Untitled");
        settle(&mut desk);
        let layout = desk.wm.taskbar_layout().expect("taskbar");
        let editor = middle(layout.task(Task::Windows(notes)).expect("button"));
        let other = middle(layout.task(Task::Windows(lone)).expect("button"));

        desk.move_to(editor.0, editor.1);
        assert!(desk.wm.task_preview().is_none(), "not yet");
        let due = desk.now + task_preview::PREVIEW_DELAY;
        assert_eq!(desk.wm.deadline(), Some(due));
        desk.wm.tick(due);
        let preview = desk.wm.task_preview_layout().expect("shown");
        let tiles: Vec<WindowId> = preview.tiles.iter().map(|&(id, _)| id).collect();
        assert_eq!(tiles, [notes, todo]);
        let bar = layout.bar;
        assert!(preview.card.bottom() < bar.y(), "over the taskbar");

        desk.move_to(other.0, other.1);
        assert_eq!(
            desk.wm.task_preview().map(TaskPreview::task),
            Some(Task::Windows(lone)),
            "at once"
        );
        desk.move_to(editor.0, editor.1);
        let preview = desk.wm.task_preview_layout().expect("shown");
        let (id, tile) = preview.tiles[0];
        desk.move_to(editor.0, preview.card.bottom() + 2);
        desk.move_to(tile.x() + 10, tile.bottom() - 10);
        assert_eq!(
            desk.wm.task_preview().and_then(TaskPreview::hovered),
            Some((id, false)),
            "the card stays as the pointer crosses onto it"
        );
        desk.click(tile.x() + 10, tile.bottom() - 10);
        assert_eq!(desk.wm.focused(), Some(notes));
        assert!(desk.wm.task_preview().is_none(), "put away");

        desk.move_to(editor.0, editor.1);
        desk.wm.tick(desk.now + task_preview::PREVIEW_DELAY);
        let preview = desk.wm.task_preview_layout().expect("shown");
        let (id, tile) = preview.tiles[1];
        let close = middle(TaskPreviewLayout::close(tile));
        desk.move_to(close.0, close.1);
        assert_eq!(
            desk.wm.task_preview().and_then(TaskPreview::hovered),
            Some((id, true))
        );
        assert_eq!(desk.down(close.0, close.1), Some(ShellAction::Close(todo)));
        desk.up(close.0, close.1);

        desk.move_to(400, 200);
        assert!(desk.wm.task_preview().is_none(), "moved off");
        assert_idle(&mut desk);
    }

    /// The pointer crosses from a button to its preview, at the foot or
    /// under a taskbar at the top, through the bar's inset over the button
    /// and the gap past it, and the card stays all the way; it rises from
    /// the taskbar's side.
    #[test]
    fn the_pointer_crosses_from_a_button_to_its_preview_without_a_gap() {
        for position in [TaskbarPosition::Bottom, TaskbarPosition::Top] {
            let mut desk = desk_with_apps(Theme::Config(Box::new(ThemeConfig {
                taskbar: Some(position),
                ..ThemeConfig::default()
            })));
            let id = desk.wm.add_window("Untitled");
            settle(&mut desk);
            let layout = desk.wm.taskbar_layout().expect("taskbar");
            let button = layout.task(Task::Windows(id)).expect("button");
            let (x, y) = middle(button);
            desk.move_to(x, y);
            let due = desk.now + task_preview::PREVIEW_DELAY;
            desk.wm.tick(due);
            desk.wm.tick(due + POPOVER_OPEN / 2);
            let (_, _, rise) = desk.wm.drawn_task_preview().expect("rising");
            let offset = rise_offset(rise, desk.wm.popovers_from_above());
            let card = desk.wm.task_preview_layout().expect("shown").card;
            let path: Vec<i32> = if position == TaskbarPosition::Top {
                assert!(card.y() > layout.bar.bottom(), "under the bar");
                assert!(offset < 0, "it rises down from the bar: {offset}");
                (y..=card.y()).collect()
            } else {
                assert!(card.bottom() < layout.bar.y(), "over the bar");
                assert!(offset > 0, "it rises up from the bar: {offset}");
                (card.bottom() - 1..=y).rev().collect()
            };
            for step in path {
                desk.move_to(x, step);
                assert!(
                    desk.wm.task_preview().is_some(),
                    "{position:?}: open at {step}"
                );
            }
        }
    }

    /// The pointer back on the button from a thumbnail lights none.
    #[test]
    fn back_on_the_button_from_a_thumbnail_lights_none() {
        let mut desk = desk_with_apps(Theme::default());
        let id = desk.wm.add_window("Untitled");
        settle(&mut desk);
        let button = middle(
            desk.wm
                .taskbar_layout()
                .and_then(|layout| layout.task(Task::Windows(id)))
                .expect("button"),
        );
        desk.move_to(button.0, button.1);
        desk.wm.tick(desk.now + task_preview::PREVIEW_DELAY);
        let (_, tile) = desk.wm.task_preview_layout().expect("shown").tiles[0];
        desk.move_to(tile.x() + 10, tile.bottom() - 10);
        assert_eq!(
            desk.wm.task_preview().and_then(TaskPreview::hovered),
            Some((id, false))
        );
        desk.wm.take_damage();
        desk.move_to(button.0, button.1);
        let preview = desk.wm.task_preview().expect("still open");
        assert_eq!(preview.hovered(), None);
        let card = desk.wm.task_preview_layout().expect("shown").card;
        assert!(redraws(&desk.wm.take_damage(), card), "redrawn unlit");
    }

    /// Closing the first window of an app's open preview keeps it open on
    /// the windows left under the same button; `Escape` puts it away.
    #[test]
    fn the_preview_follows_its_windows_and_escape_puts_it_away() {
        let mut desk = desk_with_apps(Theme::default());
        let notes = desk.wm.add_window("Notes");
        desk.wm.set_app_id(notes, "editor");
        let todo = desk.wm.add_window("Todo");
        desk.wm.set_app_id(todo, "editor");
        settle(&mut desk);
        let button = middle(
            desk.wm
                .taskbar_layout()
                .and_then(|layout| layout.task(Task::Windows(notes)))
                .expect("button"),
        );
        desk.move_to(button.0, button.1);
        desk.wm.tick(desk.now + task_preview::PREVIEW_DELAY);
        assert!(desk.wm.task_preview().is_some());

        assert!(desk.wm.remove_window(notes));
        assert_eq!(
            desk.wm.task_preview().map(TaskPreview::task),
            Some(Task::Windows(todo)),
            "it stays, on the window left"
        );
        let tiles: Vec<WindowId> = desk
            .wm
            .task_preview_layout()
            .expect("shown")
            .tiles
            .iter()
            .map(|&(id, _)| id)
            .collect();
        assert_eq!(tiles, [todo]);

        assert_eq!(desk.tap("Escape"), None);
        assert!(desk.wm.task_preview().is_none(), "Escape puts it away");
        assert_eq!(desk.wm.focused(), Some(todo), "and reaches no window");
    }

    /// The sliver at the taskbar's far end minimizes every window, and a
    /// second click brings them back as they were.
    #[test]
    fn the_show_desktop_sliver_hides_every_window_and_brings_them_back() {
        let mut desk = Desk::new(Theme::default());
        let [one, two] = ["One", "Two"].map(|title| desk.wm.add_window(title));
        let sliver = middle(desk.wm.taskbar_layout().expect("taskbar").show_desktop);
        desk.click(sliver.0, sliver.1);
        for id in [one, two] {
            assert!(desk.wm.window(id).expect("window").is_minimized());
        }
        desk.click(sliver.0, sliver.1);
        for id in [one, two] {
            assert!(!desk.wm.window(id).expect("window").is_minimized());
        }
        assert_eq!(desk.wm.focused(), Some(two));
    }

    /// A new window opens in the middle of the work area; where one
    /// already is, a step further down and right.
    #[test]
    fn a_new_window_opens_centered_and_steps_aside_from_one_there() {
        let mut desk = Desk::new(Theme::default());
        let work = desk.wm.work_area();
        let first = desk.wm.add_window("One");
        let rect = desk.wm.window(first).expect("window").rect();
        assert_eq!(
            (rect.x() + rect.width() / 2, rect.y() + rect.height() / 2),
            (
                work.x() + rect.width() / 2 + (work.width() - rect.width()) / 2,
                work.y() + rect.height() / 2 + (work.height() - rect.height()) / 2
            )
        );
        let second = desk.wm.add_window("Two");
        let next = desk.wm.window(second).expect("window").rect();
        assert_eq!(
            (next.x(), next.y()),
            (rect.x() + CASCADE_STEP, rect.y() + CASCADE_STEP)
        );
        assert!(desk.wm.remove_window(first));
        let third = desk.wm.add_window("Three");
        assert_eq!(
            desk.wm.window(third).expect("window").rect(),
            rect,
            "the middle is free again"
        );
    }

    /// Two new windows an app sizes alike before drawing open a step
    /// apart, as new windows do, rather than one over the other.
    #[test]
    fn new_windows_sized_alike_by_their_apps_still_step_aside() {
        let mut desk = Desk::new(Theme::default());
        let first = desk.wm.add_window("One");
        desk.wm.request_client_size(first, 500, 360);
        let second = desk.wm.add_window("Two");
        desk.wm.request_client_size(second, 500, 360);
        let rect = |id| desk.wm.window(id).expect("window").rect();
        let (one, two) = (rect(first), rect(second));
        assert_eq!(one.width(), two.width());
        assert_eq!(
            (two.x(), two.y()),
            (one.x() + CASCADE_STEP, one.y() + CASCADE_STEP)
        );
        let work = desk.wm.work_area();
        assert_eq!(
            (one.x() + one.width() / 2, one.y() + one.height() / 2),
            (
                work.x() + one.width() / 2 + (work.width() - one.width()) / 2,
                work.y() + one.height() / 2 + (work.height() - one.height()) / 2
            ),
            "the first in the middle"
        );
    }

    /// Crowded with windows on a short screen, the switcher's tiles keep
    /// room for their headers, and the card stays on the screen.
    #[test]
    fn the_switchers_tiles_keep_their_headers_on_crowded_and_short_screens() {
        let mut desk = Desk::new(Theme::default());
        for index in 0..40 {
            desk.wm.add_window(format!("Window {index}"));
        }
        desk.key("AltLeft", true);
        desk.tap("Tab");
        let (_, tiles) = desk.wm.switcher_layout().expect("open");
        assert!(
            tiles
                .iter()
                .all(|(_, tile)| tile.height() >= TILE_HEADER + TILE_PADDING)
        );
        desk.key("AltLeft", false);
        desk.wm.resize_viewport(WIDTH, 60);
        desk.key("AltLeft", true);
        desk.tap("Tab");
        let (card, _) = desk.wm.switcher_layout().expect("open");
        assert!(card.y() >= 0 && card.bottom() <= 60, "{card:?}");
    }

    #[test]
    fn closing_the_dragged_buttons_window_ends_the_drag() {
        let mut desk = Desk::new(Theme::default());
        let [one, two] = ["One", "Two"].map(|title| desk.wm.add_window(title));
        let slot = desk.pills()[0].1;
        let y = slot.y() + 4;
        desk.down(slot.x() + 8, y);
        desk.move_to(slot.x() + 20, y);
        assert!(desk.wm.remove_window(one));
        assert_eq!(desk.drawn_pills(), [(two, slot)]);
        desk.move_to(slot.x() + 60, y);
        assert_eq!(desk.up(slot.x() + 60, y), None);
        assert_eq!(desk.pills(), [(two, slot)]);
        assert_eq!(desk.wm.focused(), Some(two));
        desk.wm.tick(desk.now);
        assert!(!desk.wm.tick(desk.now + Duration::from_secs(1)), "at rest");
    }

    #[test]
    fn the_start_menu_fades_out_letting_clicks_through_at_once() {
        let mut desk = desk_with_apps(Theme::default());
        let window = desk.wm.add_window("Doc");
        // Filling the screen, under the menu and either side of it.
        desk.wm.set_maximized(window, true);
        // Untimed, it closes at once.
        desk.open_menu();
        desk.tap("Escape");
        assert!(desk.wm.drawn_launcher_menu().is_none());

        let start = desk.now;
        desk.open_menu();
        desk.wm.tick(start);
        desk.wm.tick(start + POPOVER_OPEN);
        assert!((desk.wm.menu_rise() - 1.0).abs() < f32::EPSILON);
        let card = desk.menu().card;
        // A press on it elsewhere closes it, and reaches the window under
        // it with no wait.
        let (x, y) = (card.x() + 100, card.y() + 100);
        let behind = desk.down(card.right() + 20, card.y() + 100);
        assert!(matches!(behind, Some(ShellAction::Pointer { .. })));
        desk.up(card.right() + 20, card.y() + 100);
        assert!(desk.wm.launcher_menu().is_none());
        assert_eq!(desk.down(x, y), Some(desk.to_app(window, x, y)));
        desk.up(x, y);
        let (_, closing) = desk.wm.drawn_launcher_menu().expect("still drawn");
        assert_eq!(closing.card, card);

        let start = start + Duration::from_secs(1);
        desk.wm.take_damage();
        assert!(desk.wm.tick(start), "it fades");
        desk.wm.tick(start + POPOVER_CLOSE / 2);
        let midway = desk.wm.menu_rise();
        assert!(midway > 0.0 && midway < 1.0, "{midway}");
        assert!(
            desk.wm
                .take_damage()
                .iter()
                .any(|rect| rect.contains(card.x(), card.y()))
        );
        // Reopened midway, it rises from where it had faded to.
        desk.open_menu();
        desk.wm.tick(start + POPOVER_CLOSE / 2);
        assert!((desk.wm.menu_rise() - midway).abs() < f32::EPSILON);
        desk.wm.tick(start + POPOVER_CLOSE / 2 + POPOVER_OPEN);
        assert!((desk.wm.menu_rise() - 1.0).abs() < f32::EPSILON);

        // Faded out, it is let go, its last frame drawn.
        let start = start + Duration::from_secs(1);
        desk.tap("Escape");
        desk.wm.tick(start);
        desk.wm.take_damage();
        assert!(!desk.wm.tick(start + POPOVER_CLOSE));
        assert!(desk.wm.drawn_launcher_menu().is_none());
        assert!(
            desk.wm
                .take_damage()
                .iter()
                .any(|rect| rect.contains(card.x(), card.y())),
            "where it was"
        );
        assert!(!desk.wm.tick(start + POPOVER_CLOSE));
        assert_eq!(desk.wm.take_damage(), []);
    }

    #[test]
    fn windows_ease_in_minimize_out_of_reach_at_once_and_ease_back() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("Doc");
        let motion = |desk: &Desk| desk.wm.window_motion(desk.wm.window(id).expect("window"));
        assert!(motion(&desk).is_rest(), "untimed, it shows at once");

        // Opening: from a little smaller, lower and clear.
        let start = desk.now;
        assert!(desk.wm.tick(start));
        let opened = motion(&desk);
        assert!((opened.scale - OPEN_SCALE).abs() < 1e-6, "{opened:?}");
        assert!((opened.dy - OPEN_DROP).abs() < 1e-6 && opened.opacity.abs() < f32::EPSILON);
        desk.wm.tick(start + WINDOW_OPEN / 2);
        let midway = motion(&desk);
        assert!(
            midway.scale > OPEN_SCALE && midway.scale < 1.0,
            "{midway:?}"
        );
        assert!(midway.dy > 0.0 && midway.opacity > 0.0 && !midway.is_rest());
        desk.wm.tick(start + WINDOW_OPEN);
        assert!(motion(&desk).is_rest());
        assert!(!desk.wm.tick(start + WINDOW_OPEN));

        // Minimizing: nothing reaches it from the press on, but it is
        // drawn, over the rest, until it has eased out.
        let start = start + Duration::from_secs(1);
        let rect = desk.rect(id);
        let (x, y) = (rect.x() + 100, rect.y() + 100);
        let pill = desk.pills()[0].1;
        desk.click(pill.x() + 8, pill.y() + 4);
        assert!(desk.wm.window(id).expect("window").is_minimized());
        assert_eq!(desk.down(x, y), None, "the desktop");
        desk.up(x, y);
        assert_eq!(desk.wm.drawn_windows().count(), 0, "untimed, gone");
        desk.wm.tick(start);
        desk.wm.take_damage();
        desk.wm.tick(start + WINDOW_MINIMIZE / 2);
        assert_eq!(
            desk.wm.drawn_windows().map(Window::id).collect::<Vec<_>>(),
            [id]
        );
        let midway = motion(&desk);
        assert!(
            midway.scale > MINIMIZE_SCALE && midway.scale < 1.0,
            "{midway:?}"
        );
        assert!(midway.dy > 0.0 && midway.dy < to_f32(MINIMIZE_DROP));
        assert!(
            desk.wm
                .take_damage()
                .iter()
                .any(|area| area.contains(rect.x(), rect.bottom() + MINIMIZE_DROP)),
            "down to where it sinks"
        );
        desk.wm.tick(start + WINDOW_MINIMIZE);
        assert_eq!(desk.wm.drawn_windows().count(), 0);

        // Restored, it eases back the way it went.
        let start = start + Duration::from_secs(1);
        desk.click(pill.x() + 8, pill.y() + 4);
        assert_eq!(desk.wm.focused(), Some(id));
        desk.wm.tick(start);
        let restored = motion(&desk);
        assert!(
            (restored.scale - MINIMIZE_SCALE).abs() < 1e-6,
            "{restored:?}"
        );
        assert!(restored.opacity.abs() < f32::EPSILON);
        desk.wm.tick(start + WINDOW_MINIMIZE);
        assert!(motion(&desk).is_rest());
        desk.wm.tick(start + Duration::from_secs(1));
        desk.wm.take_damage();
        assert!(!desk.wm.tick(start + Duration::from_secs(2)));
        assert_eq!(desk.wm.take_damage(), [], "at rest, nothing to draw");
        assert!(!desk.wm.has_active_animations());
    }

    #[test]
    fn resetting_input_during_a_pill_drag_redraws_the_taskbar() {
        let mut desk = Desk::new(Theme::default());
        let first = desk.wm.add_window("First");
        let _second = desk.wm.add_window("Second");
        let pill = desk.pills()[0].1;
        let (x, y) = (pill.x() + 10, pill.y() + 10);
        desk.down(x, y);
        desk.move_to(x + 40, y);
        assert_ne!(desk.drawn_pill(first), pill, "dragged away from its slot");
        desk.wm.take_damage();
        desk.wm.reset_input();
        assert_eq!(desk.drawn_pill(first), pill, "snapped back on reset");
        let bar = desk.wm.taskbar_layout().expect("taskbar").bar;
        assert!(
            desk.wm.take_damage().contains(&bar),
            "the whole taskbar is redrawn so no ghost pill stays behind"
        );
    }

    /// The middle of `rect`.
    fn middle(rect: Rect) -> (i32, i32) {
        (rect.x() + rect.width() / 2, rect.y() + rect.height() / 2)
    }

    /// Settles every animation of `desk` and what it redraws, so only what
    /// follows counts.
    fn settle(desk: &mut Desk) {
        for _ in 0..2 {
            desk.now += Duration::from_secs(1);
            desk.wm.tick(desk.now);
        }
        desk.wm.take_damage();
    }

    /// Whether `damage` redraws all of `area`.
    fn redraws(damage: &[Rect], area: Rect) -> bool {
        damage.iter().any(|rect| rect.intersect(area) == Some(area))
    }

    #[test]
    fn a_taskbar_tooltip_shows_once_the_pointer_rests_and_goes_when_it_leaves() {
        let mut desk = Desk::new(Theme::default());
        desk.wm
            .add_window("Quarterly report draft, final version (2)");
        settle(&mut desk);
        let sliver = desk.wm.taskbar_layout().expect("taskbar").show_desktop;
        assert_eq!(desk.wm.deadline(), None, "idle: nothing waits");

        let (x, y) = middle(sliver);
        desk.move_to(x, y);
        let due = desk.now + TOOLTIP_DWELL;
        assert_eq!(desk.wm.deadline(), Some(due));
        desk.move_to(x + 2, y);
        assert_eq!(desk.wm.deadline(), Some(due), "moving on it keeps the wait");
        // The button lights meanwhile, its last frame drawn once.
        desk.wm.tick(desk.now);
        while desk.wm.tick(desk.now + FAST) {}
        desk.wm.take_damage();
        let early = due
            .checked_sub(Duration::from_millis(1))
            .expect("a moment before");
        desk.wm.tick(early);
        assert_eq!(desk.wm.tooltip(), None, "not before the dwell");
        assert_eq!(desk.wm.take_damage(), []);

        desk.wm.tick(due);
        assert_eq!(desk.wm.tooltip(), Some(("Show desktop", sliver)));
        let area = desk.wm.tooltip_area().expect("shown");
        assert!(area.bottom() <= sliver.y(), "over the taskbar at the foot");
        assert_eq!(desk.wm.take_damage(), [area]);
        assert_eq!(desk.wm.deadline(), None);

        desk.move_to(x, y - 200);
        assert_eq!(desk.wm.tooltip(), None);
        assert_eq!(desk.wm.deadline(), None, "moved off: it waits no more");
        assert!(redraws(&desk.wm.take_damage(), area));
    }

    #[test]
    fn a_press_or_a_key_puts_the_tooltip_away() {
        let mut desk = Desk::new(Theme::default());
        desk.wm
            .set_clock("09:41", "Friday, 11 December 2026", 20_798);
        settle(&mut desk);
        let layout = desk.wm.taskbar_layout().expect("taskbar");
        let (sliver, clock) = (layout.show_desktop, layout.clock.expect("clock"));

        // Shown, then a press puts it away, and pressing again or resting
        // on still doesn't bring it back.
        let (x, y) = middle(sliver);
        desk.move_to(x, y);
        desk.wm.tick(desk.now + TOOLTIP_DWELL);
        assert_eq!(desk.wm.tooltip(), Some(("Show desktop", sliver)));
        desk.down(x, y);
        desk.up(x, y);
        assert_eq!(desk.wm.tooltip(), None);
        assert_eq!(desk.wm.deadline(), None);
        desk.move_to(x + 1, y);
        assert_eq!(
            desk.wm.deadline(),
            None,
            "until it moves onto something anew"
        );

        // Waiting, a key ends the wait.
        let (x, y) = middle(clock);
        desk.move_to(x, y);
        assert!(desk.wm.deadline().is_some());
        desk.key("ShiftLeft", true);
        assert_eq!(desk.wm.deadline(), None);
        desk.wm.tick(desk.now + TOOLTIP_DWELL);
        assert_eq!(desk.wm.tooltip(), None);

        // The clock's tooltip is the date.
        desk.move_to(x, y - 200);
        desk.move_to(x, y);
        desk.wm.tick(desk.now + TOOLTIP_DWELL);
        assert_eq!(desk.wm.tooltip(), Some(("Friday, 11 December 2026", clock)));
    }

    #[test]
    fn a_toast_fades_in_shows_fades_out_and_leaves_nothing_waiting() {
        let mut desk = Desk::new(Theme::default());
        settle(&mut desk);
        let start = desk.now;
        desk.wm.show_toast(
            ToastKind::Failed,
            "Couldn't rename \u{201c}notes.md\u{201d}",
            start,
        );
        let area = desk.wm.toast_area().expect("a toast");
        assert!(
            area.bottom() - SHADOW_EXTENT - TOAST_RISE <= desk.wm.work_area().bottom(),
            "its card above the taskbar"
        );
        assert_eq!(desk.wm.take_damage(), [area]);
        assert_eq!(
            desk.wm.deadline(),
            Some(start + TOAST_LIFE.saturating_sub(FAST))
        );
        let opacity = |desk: &Desk| desk.wm.drawn_toast().map_or(0.0, |(_, _, opacity)| opacity);

        assert!(desk.wm.tick(start + FAST / 2), "fading in");
        assert!(opacity(&desk) > 0.0 && opacity(&desk) < 1.0);
        assert_eq!(desk.wm.take_damage(), [area]);
        assert!(!desk.wm.tick(start + FAST), "shown");
        assert!((opacity(&desk) - 1.0).abs() < f32::EPSILON);
        assert_eq!(desk.wm.take_damage(), [area], "the fade's last frame");
        assert!(!desk.wm.tick(start + Duration::from_secs(1)));
        assert_eq!(
            desk.wm.take_damage(),
            [],
            "shown, it waits for its deadline"
        );
        assert_eq!(
            desk.wm.drawn_toast(),
            Some((
                ToastKind::Failed,
                "Couldn't rename \u{201c}notes.md\u{201d}",
                1.0
            ))
        );

        assert!(
            desk.wm.tick(start + TOAST_LIFE.saturating_sub(FAST / 2)),
            "fading out"
        );
        assert!(opacity(&desk) > 0.0 && opacity(&desk) < 1.0);
        assert!(!desk.wm.tick(start + TOAST_LIFE));
        assert_eq!(desk.wm.toast(), None, "gone");
        assert_eq!(desk.wm.take_damage(), [area]);
        assert_eq!(desk.wm.deadline(), None);
        assert!(!desk.wm.tick(start + TOAST_LIFE + Duration::from_secs(1)));
        assert_eq!(desk.wm.take_damage(), [], "idle");
    }

    #[test]
    fn a_new_toast_takes_the_place_of_the_one_showing() {
        let mut desk = Desk::new(Theme::default());
        let start = desk.now;
        desk.wm.show_toast(ToastKind::Note, "One", start);
        desk.wm.tick(start + Duration::from_secs(2));
        let later = start + Duration::from_secs(2);
        desk.wm.show_toast(ToastKind::Done, "Two", later);
        assert_eq!(desk.wm.toast(), Some("Two"));
        assert_eq!(
            desk.wm.deadline(),
            Some(later + TOAST_LIFE.saturating_sub(FAST))
        );
        desk.wm.tick(start + TOAST_LIFE);
        assert_eq!(
            desk.wm.drawn_toast(),
            Some((ToastKind::Done, "Two", 1.0)),
            "its own life, from when it showed"
        );
    }

    /// Lets everything `desk` set off run out, then checks it sits idle:
    /// nothing to redraw and nothing to wait for.
    fn assert_idle(desk: &mut Desk) {
        for _ in 0..3 {
            desk.now += Duration::from_secs(2);
            desk.wm.tick(desk.now);
        }
        desk.wm.take_damage();
        desk.now += Duration::from_secs(2);
        assert!(!desk.wm.tick(desk.now), "nothing moves");
        assert_eq!(desk.wm.take_damage(), [], "nothing to redraw");
        assert_eq!(desk.wm.deadline(), None, "nothing to wait for");
    }

    /// A desk with the apps of [`desk_with_apps`] and an empty desktop,
    /// settled.
    fn desk_with_desktop() -> Desk {
        let mut desk = desk_with_apps(Theme::default());
        desk.wm
            .set_desktop(PathBuf::from("/home/seat/Desktop"), Vec::new());
        settle(&mut desk);
        desk
    }

    /// The layout of the desktop with the apps `pinned` and no icons.
    fn pinned_layout(pinned: &[&str]) -> DesktopLayout {
        DesktopLayout {
            slots: BTreeMap::new(),
            pinned_apps: pinned.iter().map(|&id| id.to_owned()).collect(),
        }
    }

    impl Desk {
        /// The pinned apps' icons on the taskbar, by their apps' names.
        fn pinned(&self) -> Vec<(String, Rect)> {
            self.wm
                .taskbar_layout()
                .expect("taskbar")
                .pinned
                .into_iter()
                .map(|(index, icon)| {
                    let app = self.wm.pinned_app(index).expect("an app");
                    (app.name.clone(), icon)
                })
                .collect()
        }

        /// Just the names of [`Desk::pinned`].
        fn pinned_names(&self) -> Vec<String> {
            self.pinned().into_iter().map(|(name, _)| name).collect()
        }

        /// A spot on the taskbar between `x` and the bar's middle.
        fn on_bar(&self, x: i32) -> (i32, i32) {
            let bar = self.wm.taskbar_layout().expect("taskbar").bar;
            (x, bar.y() + bar.height() / 2)
        }

        /// Opens the Start menu and carries its `index`th app over the
        /// desktop to `to`, still held.
        fn carry_app(&mut self, index: usize, to: (i32, i32)) {
            self.open_menu();
            let (x, y) = self.item(index);
            self.down(x, y);
            self.move_to(x + 40, y - 120);
            self.move_to(to.0, to.1);
        }

        /// A press and release of the secondary button at `at`.
        fn right_click(&mut self, (x, y): (i32, i32)) -> Option<ShellAction> {
            let pressed = self.press(x, y, MouseButton::Right);
            self.release(x, y, MouseButton::Right).or(pressed)
        }

        /// The open context menu's lines.
        fn menu_lines(&self) -> Vec<MenuLine> {
            self.wm
                .context_menu()
                .map(|menu| menu.lines.clone())
                .unwrap_or_default()
        }

        /// Picks the open context menu's item `command` with the pointer.
        fn pick(&mut self, command: MenuCommand) -> Option<ShellAction> {
            let menu = self.wm.context_menu().expect("a menu");
            let index = menu
                .lines
                .iter()
                .position(|line| *line == MenuLine::Item(command))
                .expect("listed");
            let (x, y) = middle(menu.item(index).expect("a row"));
            let action = self.down(x, y);
            self.up(x, y);
            action
        }

        /// `code` pressed while the logo key is held.
        fn logo(&mut self, code: &str) -> Option<ShellAction> {
            self.key("MetaLeft", true);
            let action = self.tap(code);
            self.key("MetaLeft", false);
            action
        }
    }

    #[test]
    fn a_start_menu_app_dropped_on_the_taskbar_is_pinned_where_its_mark_shows() {
        let mut desk = desk_with_desktop();
        let layout = desk.wm.taskbar_layout().expect("taskbar");
        let empty = desk.on_bar(layout.bar.x() + 600);
        desk.carry_app(1, empty);
        let mark = desk.wm.taskbar_pin_mark().expect("marked");
        assert!(
            mark.x() > layout.launcher.right() && mark.right() < layout.launcher.right() + BAR.edge,
            "between the launcher and where the icons start: {mark:?}"
        );
        assert!(layout.bar.contains(mark.x(), mark.y()) && mark.bottom() <= layout.bar.bottom());
        assert_eq!(desk.wm.cursor(), "copy");
        assert!(redraws(&desk.wm.take_damage(), mark));
        assert_eq!(desk.up(empty.0, empty.1), None, "the taskbar keeps it");
        assert_eq!(desk.wm.pinned_apps(), ["calc"]);
        assert_eq!(desk.wm.toast(), Some("Pinned Calculator"));
        assert_eq!(desk.wm.taskbar_pin_mark(), None);
        assert!(redraws(&desk.wm.take_damage(), mark), "the mark goes");
        let pinned = desk.pinned();
        let icon = pinned[0].1;
        assert_eq!(pinned, [("Calculator".to_owned(), icon)]);
        assert_eq!(
            (icon.x(), icon.width(), icon.height()),
            (layout.launcher.right() + BAR.edge, TASK_BUTTON, BAR.item),
            "an app's button right after the launcher"
        );
        let saved = desk.wm.take_desktop_layout().expect("to save");
        assert_eq!(saved.pinned_apps, ["calc"], "kept for the next boot");
        assert_eq!(desk.wm.take_desktop_layout(), None, "saved once");

        // Before the icon's middle it goes before it, past it after it;
        // the mark moves from gap to gap.
        desk.carry_app(2, (icon.x() + 4, icon.y() + 4));
        let before = desk.wm.taskbar_pin_mark().expect("marked");
        assert_eq!(before, mark);
        desk.wm.take_damage();
        desk.move_to(icon.right() - 4, icon.y() + 4);
        let after = desk.wm.taskbar_pin_mark().expect("marked");
        assert!(after.x() > icon.right() && after.right() <= icon.right() + BAR.gap);
        let damage = desk.wm.take_damage();
        assert!(redraws(&damage, before) && redraws(&damage, after));
        desk.move_to(icon.x() + 4, icon.y() + 4);
        desk.up(icon.x() + 4, icon.y() + 4);
        assert_eq!(desk.wm.pinned_apps(), ["editor", "calc"]);
        desk.carry_app(3, empty);
        desk.up(empty.0, empty.1);
        assert_eq!(desk.wm.pinned_apps(), ["editor", "calc", "files"]);
        assert_eq!(desk.pinned_names(), ["Text Editor", "Calculator", "Files"]);

        // A pinned app dropped again moves; dropped on the launcher or
        // the desktop, it is not pinned.
        let first = desk.pinned()[0].1;
        desk.carry_app(3, (first.x() + 4, first.y() + 4));
        desk.up(first.x() + 4, first.y() + 4);
        assert_eq!(desk.wm.pinned_apps(), ["files", "editor", "calc"]);
        let (x, y) = desk.launcher();
        desk.carry_app(0, (x, y));
        assert_eq!(desk.wm.taskbar_pin_mark(), None);
        assert_eq!(desk.up(x, y), None);
        desk.carry_app(0, (600, 300));
        assert_eq!(desk.wm.taskbar_pin_mark(), None);
        assert!(matches!(
            desk.up(600, 300),
            Some(ShellAction::AddToDesktop { .. })
        ));
        assert_eq!(desk.wm.pinned_apps(), ["files", "editor", "calc"]);
        assert_idle(&mut desk);
    }

    #[test]
    fn no_more_apps_than_fit_are_pinned() {
        let mut desk = desk_with_desktop();
        let full: Vec<String> = (0..MAX_PINNED_APPS).map(|n| format!("app{n}")).collect();
        let ids: Vec<&str> = full.iter().map(String::as_str).collect();
        desk.wm.set_desktop_layout(pinned_layout(&ids));
        let empty = desk.on_bar(600);
        desk.carry_app(1, empty);
        assert_eq!(desk.wm.taskbar_pin_mark(), None, "no room is marked");
        assert_eq!(desk.wm.cursor(), "no-drop");
        assert_eq!(desk.up(empty.0, empty.1), None);
        assert_eq!(desk.wm.pinned_apps(), full);
        assert_eq!(desk.wm.toast(), None);
    }

    #[test]
    fn a_pinned_app_dropped_on_its_own_place_changes_nothing_and_moved_is_kept_unsaid() {
        let mut desk = desk_with_desktop();
        desk.wm
            .set_desktop_layout(pinned_layout(&["calc", "editor"]));
        settle(&mut desk);
        let calc = desk.pinned()[0].1;
        desk.carry_app(1, (calc.x() + 4, calc.y() + 4));
        desk.up(calc.x() + 4, calc.y() + 4);
        assert_eq!(desk.wm.pinned_apps(), ["calc", "editor"]);
        assert_eq!(desk.wm.toast(), None, "pinned already");
        assert_eq!(desk.wm.take_desktop_layout(), None, "nothing to keep");

        let editor = desk.pinned()[1].1;
        desk.carry_app(1, (editor.right() - 4, editor.y() + 4));
        desk.up(editor.right() - 4, editor.y() + 4);
        assert_eq!(desk.wm.pinned_apps(), ["editor", "calc"]);
        assert_eq!(desk.wm.toast(), None, "moved, not pinned");
        let saved = desk.wm.take_desktop_layout().expect("to save");
        assert_eq!(saved.pinned_apps, ["editor", "calc"]);
    }

    #[test]
    fn a_start_menu_app_is_pinned_where_it_is_released_not_where_it_last_moved() {
        let mut desk = desk_with_desktop();
        desk.wm.set_desktop_layout(pinned_layout(&["editor"]));
        settle(&mut desk);
        let editor = desk.pinned()[0].1;
        let empty = desk.on_bar(600);
        desk.carry_app(1, empty);
        assert!(
            desk.wm.taskbar_pin_mark().is_some(),
            "marked after the icon"
        );
        desk.up(editor.x() + 4, editor.y() + 4);
        assert_eq!(desk.wm.pinned_apps(), ["calc", "editor"], "before it");
        assert_eq!(desk.wm.toast(), Some("Pinned Calculator"));
    }

    #[test]
    fn window_buttons_keep_their_room_however_many_apps_are_pinned() {
        let mut desk = Desk::new(Theme::default());
        let ids: Vec<String> = (0..MAX_PINNED_APPS).map(|n| format!("app{n}")).collect();
        desk.wm
            .set_apps(ids.iter().map(|id| entry(id, id, None, false)).collect());
        let pinned: Vec<&str> = ids.iter().map(String::as_str).collect();
        desk.wm.set_desktop_layout(pinned_layout(&pinned));
        desk.wm.resize_viewport(800, 600);
        let windows: Vec<WindowId> = (0..3)
            .map(|n| desk.wm.add_window(format!("Window {n}")))
            .collect();
        settle(&mut desk);
        let layout = desk.wm.taskbar_layout().expect("taskbar");
        let buttons: Vec<WindowId> = layout.pills.iter().map(|&(id, _)| id).collect();
        assert_eq!(buttons, windows, "every window has its button");
        let shown = layout.pinned.len();
        assert!(
            shown > 0 && shown < MAX_PINNED_APPS,
            "as many icons as fit in the rest: {shown}"
        );
        let last = layout.pinned[shown - 1].1;
        assert!(last.right() < layout.pills[0].1.x(), "before the windows");
    }

    #[test]
    fn a_pinned_apps_button_stays_in_place_and_takes_its_windows() {
        let mut desk = desk_with_apps(Theme::default());
        desk.wm
            .set_desktop_layout(pinned_layout(&["editor", "gone", "calc"]));
        settle(&mut desk);
        assert_eq!(desk.pinned_names(), ["Text Editor", "Calculator"]);
        let before = desk.pinned();
        let id = desk.wm.add_window("notes.txt");
        let layout = desk.wm.taskbar_layout().expect("taskbar");
        assert_eq!(
            layout.pills.iter().map(|&(id, _)| id).collect::<Vec<_>>(),
            [id],
            "its own button until its app is known"
        );
        assert!(
            layout.pinned[1].1.right() < layout.pills[0].1.x(),
            "after the pinned apps"
        );
        desk.wm.take_damage();
        desk.wm.set_app_id(id, "editor");
        assert_eq!(desk.pinned(), before, "anchored where it was");
        assert_eq!(desk.wm.task_windows(Task::Pinned(0)), [id]);
        assert_eq!(desk.pills(), [], "under its app's button");
        let layout = desk.wm.taskbar_layout().expect("taskbar");
        assert!(redraws(&desk.wm.take_damage(), layout.bar));
        desk.wm.remove_window(id);
        assert_eq!(desk.pinned(), before);
        assert_eq!(desk.wm.task_windows(Task::Pinned(0)), []);
        assert_eq!(
            desk.wm.pinned_apps(),
            ["editor", "gone", "calc"],
            "an app not installed stays pinned"
        );

        // Resting on one names it; a click starts it.
        settle(&mut desk);
        let icon = desk.pinned()[1].1;
        let (x, y) = middle(icon);
        desk.move_to(x, y);
        assert_eq!(desk.wm.hover(), Some(Hover::Pinned(2)));
        desk.wm.tick(desk.now + TOOLTIP_DWELL);
        assert_eq!(desk.wm.tooltip(), Some(("Calculator", icon)));
        assert_eq!(desk.down(x, y), None, "a press alone starts nothing");
        assert!(launched("Calculator")(&desk.up(x, y)));
        assert_idle(&mut desk);
    }

    #[test]
    fn a_pinned_apps_menu_opens_or_unpins_it() {
        let mut desk = desk_with_apps(Theme::default());
        desk.wm.set_desktop_layout(pinned_layout(&["calc"]));
        settle(&mut desk);
        let icon = middle(desk.pinned()[0].1);
        desk.right_click(icon);
        assert_eq!(
            desk.menu_lines(),
            [
                MenuLine::Item(MenuCommand::OpenApp),
                MenuLine::Item(MenuCommand::UnpinFromTaskbar)
            ]
        );
        assert_eq!(MenuCommand::OpenApp.label(), "Open");
        assert!(launched("Calculator")(&desk.pick(MenuCommand::OpenApp)));
        assert_eq!(desk.wm.context_menu(), None);
        desk.right_click(icon);
        assert_eq!(desk.pick(MenuCommand::UnpinFromTaskbar), None);
        assert_eq!(desk.wm.pinned_apps(), Vec::<String>::new());
        assert_eq!(desk.pinned(), []);
        assert!(desk.wm.take_desktop_layout().is_some(), "kept unpinned");
        assert_idle(&mut desk);
    }

    #[test]
    fn an_app_pinned_from_its_window_after_an_idle_pause_says_so_for_the_toasts_whole_life() {
        let mut desk = desk_with_apps(Theme::default());
        let id = desk.wm.add_window("notes.txt");
        desk.wm.set_app_id(id, "editor");
        settle(&mut desk);
        let pill = middle(desk.pills()[0].1);
        // Idle: nothing moves, so nothing ticks the shell for a while.
        desk.now += Duration::from_secs(5);

        desk.right_click(pill);
        desk.pick(MenuCommand::PinToTaskbar);
        let pinned = desk.now;
        for at in [pinned, pinned + TOAST_LIFE.saturating_sub(FAST)] {
            desk.wm.tick(at);
            assert_eq!(desk.wm.toast(), Some("Pinned Text Editor"));
        }
        desk.wm.tick(pinned + TOAST_LIFE);
        assert_eq!(desk.wm.toast(), None);
    }

    #[test]
    fn a_window_buttons_menu_minimizes_maximizes_pins_and_closes_it() {
        let mut desk = desk_with_apps(Theme::default());
        let id = desk.wm.add_window("notes.txt");
        desk.wm.set_app_id(id, "editor");
        settle(&mut desk);
        let layout = desk.wm.taskbar_layout().expect("taskbar");
        let pill = middle(desk.pills()[0].1);
        let window = |desk: &Desk| {
            let window = desk.wm.window(id).expect("open");
            (window.is_minimized(), window.placement())
        };
        let lines = |first: [MenuCommand; 3]| {
            let mut lines: Vec<MenuLine> = first.into_iter().map(MenuLine::Item).collect();
            lines.extend([MenuLine::Divider, MenuLine::Item(MenuCommand::Close)]);
            lines
        };

        desk.right_click(pill);
        assert_eq!(
            desk.menu_lines(),
            lines([
                MenuCommand::Minimize,
                MenuCommand::Maximize,
                MenuCommand::PinToTaskbar
            ])
        );
        let card = desk.wm.context_menu().expect("open").rect;
        assert!(
            card.bottom() < layout.bar.y(),
            "over the taskbar at the foot"
        );
        assert_eq!(desk.pick(MenuCommand::Minimize), None);
        assert_eq!(window(&desk), (true, Placement::Normal));
        desk.right_click(pill);
        assert_eq!(desk.menu_lines()[0], MenuLine::Item(MenuCommand::Restore));
        desk.pick(MenuCommand::Restore);
        assert_eq!(window(&desk), (false, Placement::Normal));
        assert_eq!(desk.wm.focused(), Some(id));
        desk.right_click(pill);
        desk.pick(MenuCommand::Maximize);
        assert_eq!(window(&desk), (false, Placement::Maximized));
        desk.right_click(pill);
        assert_eq!(
            desk.menu_lines()[1],
            MenuLine::Item(MenuCommand::Unmaximize)
        );
        desk.pick(MenuCommand::Unmaximize);
        assert_eq!(window(&desk), (false, Placement::Normal));

        desk.right_click(pill);
        desk.pick(MenuCommand::PinToTaskbar);
        assert_eq!(desk.wm.pinned_apps(), ["editor"]);
        assert_eq!(desk.wm.toast(), Some("Pinned Text Editor"));
        assert_eq!(
            desk.pinned(),
            [("Text Editor".to_owned(), layout.pills[0].1)],
            "its button, pinned in place"
        );
        assert_eq!(desk.pills(), []);
        desk.right_click(pill);
        assert_eq!(
            desk.menu_lines(),
            lines([
                MenuCommand::Minimize,
                MenuCommand::Maximize,
                MenuCommand::UnpinFromTaskbar
            ])
        );
        desk.pick(MenuCommand::UnpinFromTaskbar);
        assert_eq!(desk.wm.pinned_apps(), Vec::<String>::new());

        desk.right_click(pill);
        assert_eq!(desk.pick(MenuCommand::Close), Some(ShellAction::Close(id)));

        // A window of no Start menu app has nothing to pin.
        desk.wm.add_window("Mystery");
        let pill = middle(desk.pills()[1].1);
        desk.right_click(pill);
        assert_eq!(
            desk.menu_lines(),
            [
                MenuLine::Item(MenuCommand::Minimize),
                MenuLine::Item(MenuCommand::Maximize),
                MenuLine::Divider,
                MenuLine::Item(MenuCommand::Close)
            ]
        );
        desk.tap("Escape");
        assert_eq!(desk.wm.context_menu(), None);
        assert_idle(&mut desk);
    }

    #[test]
    fn the_taskbars_menu_moves_it_shows_the_desktop_and_opens_settings() {
        let mut desk = desk_with_apps(Theme::default());
        let window = desk.wm.add_window("One");
        settle(&mut desk);
        let layout = desk.wm.taskbar_layout().expect("taskbar");
        let empty = desk.on_bar(layout.bar.x() + 700);
        desk.right_click(empty);
        assert_eq!(
            desk.menu_lines(),
            [
                MenuLine::Item(MenuCommand::TaskbarPosition),
                MenuLine::Item(MenuCommand::ShowDesktop),
                MenuLine::Divider,
                MenuLine::Item(MenuCommand::Settings)
            ]
        );
        let shortcut = desk
            .wm
            .context_menu()
            .expect("open")
            .entries()
            .into_iter()
            .find_map(|entry| match entry {
                MenuEntry::Item(item) if item.label == "Show desktop" => item.shortcut,
                _ => None,
            });
        assert_eq!(shortcut, Some("Logo+D"));
        let card = desk.wm.context_menu().expect("open").rect;
        assert!(
            card.bottom() < layout.bar.y(),
            "over the taskbar at the foot"
        );

        // The keyboard opens `Taskbar position`, the edge it is along
        // checked, and picks the top.
        let checks = |desk: &Desk| -> Vec<(String, Option<bool>)> {
            let submenu = desk.wm.context_menu().and_then(|menu| menu.submenu.clone());
            submenu
                .expect("a submenu")
                .entries(|index| index)
                .into_iter()
                .filter_map(|entry| match entry {
                    MenuEntry::Item(item) => Some((item.label.to_owned(), item.checked)),
                    _ => None,
                })
                .collect()
        };
        desk.tap("ArrowDown");
        desk.tap("ArrowRight");
        assert_eq!(
            checks(&desk),
            [
                ("Bottom".to_owned(), Some(true)),
                ("Top".to_owned(), Some(false))
            ]
        );
        desk.tap("ArrowDown");
        assert_eq!(
            desk.tap("Enter"),
            Some(ShellAction::SetTaskbarPosition(TaskbarPosition::Top))
        );
        assert_eq!(desk.wm.context_menu(), None);

        // Moved there as Settings moves it, its menu opens under it.
        desk.wm.set_theme(Theme::Config(Box::new(ThemeConfig {
            taskbar: Some(TaskbarPosition::Top),
            ..ThemeConfig::default()
        })));
        settle(&mut desk);
        let layout = desk.wm.taskbar_layout().expect("taskbar");
        let empty = desk.on_bar(layout.bar.x() + 700);
        desk.right_click(empty);
        let card = desk.wm.context_menu().expect("open").rect;
        assert!(
            card.y() > layout.bar.bottom(),
            "under the taskbar at the top"
        );
        desk.tap("ArrowDown");
        desk.tap("ArrowRight");
        assert_eq!(
            checks(&desk),
            [
                ("Bottom".to_owned(), Some(false)),
                ("Top".to_owned(), Some(true))
            ]
        );
        desk.tap("Escape");
        assert_eq!(desk.wm.context_menu(), None);

        // `Show desktop` minimizes the window, and again shows it.
        desk.right_click(empty);
        assert_eq!(desk.pick(MenuCommand::ShowDesktop), None);
        assert!(desk.wm.window(window).expect("open").is_minimized());
        desk.right_click(empty);
        desk.pick(MenuCommand::ShowDesktop);
        assert_eq!(desk.wm.focused(), Some(window));

        // `Settings` opens Settings; a press elsewhere closes the menu.
        desk.right_click(empty);
        assert_eq!(
            desk.pick(MenuCommand::Settings),
            Some(ShellAction::OpenSettings)
        );
        desk.right_click(empty);
        desk.click(640, 500);
        assert_eq!(desk.wm.context_menu(), None);
        assert_idle(&mut desk);
    }

    #[test]
    fn logo_d_minimizes_every_window_then_shows_just_those_again() {
        let mut desk = Desk::new(Theme::default());
        let first = desk.wm.add_window("A");
        let second = desk.wm.add_window("B");
        let third = desk.wm.add_window("C");
        desk.wm.minimize_window(first);
        desk.wm.focus_window(second);
        settle(&mut desk);
        let shown =
            |desk: &Desk| -> Vec<WindowId> { desk.wm.visible_windows().map(Window::id).collect() };
        assert_eq!(shown(&desk), [third, second]);

        assert_eq!(desk.logo("KeyD"), None);
        assert_eq!(shown(&desk), []);
        assert_eq!(desk.wm.focused(), None);
        desk.logo("KeyD");
        assert_eq!(
            shown(&desk),
            [third, second],
            "as they were, the one minimized before left so"
        );
        assert_eq!(desk.wm.focused(), Some(second));

        // A window opening, or one restored, forgets what was minimized.
        desk.logo("KeyD");
        let fourth = desk.wm.add_window("D");
        desk.logo("KeyD");
        desk.logo("KeyD");
        assert_eq!(shown(&desk), [fourth]);
        desk.logo("KeyD");
        let pill = desk
            .pills()
            .into_iter()
            .find(|&(id, _)| id == third)
            .expect("a button")
            .1;
        let (x, y) = middle(pill);
        desk.click(x, y);
        assert_eq!(shown(&desk), [third]);
        desk.logo("KeyD");
        desk.wm.remove_window(third);
        desk.logo("KeyD");
        assert_eq!(shown(&desk), [], "a window closed meanwhile isn't back");
        assert_idle(&mut desk);
    }

    #[test]
    fn the_switchers_arrows_move_its_highlight_and_a_click_on_a_tile_shows_its_window() {
        let mut desk = Desk::new(Theme::default());
        let first = desk.wm.add_window("A");
        let second = desk.wm.add_window("B");
        let third = desk.wm.add_window("C");
        desk.wm.minimize_window(first);
        settle(&mut desk);
        let selected = |desk: &Desk| {
            let switcher = desk.wm.switcher().expect("open");
            switcher.order[switcher.selected]
        };

        desk.key("AltLeft", true);
        desk.key("Tab", true);
        desk.key("Tab", false);
        assert_eq!(
            desk.wm.switcher().expect("open").order,
            [third, second, first]
        );
        assert_eq!(selected(&desk), second);
        settle(&mut desk);
        let (card, tiles) = desk.wm.switcher_layout().expect("open");
        desk.tap("ArrowRight");
        assert_eq!(selected(&desk), first);
        let damage = desk.wm.take_damage();
        assert!(!damage.is_empty() && all_within(&damage, card.outset(SHADOW_EXTENT)));
        desk.tap("ArrowRight");
        assert_eq!(selected(&desk), third, "round from the last to the first");
        desk.tap("ArrowLeft");
        assert_eq!(selected(&desk), first, "and back");

        // A click on first tile shows its window, restored, and closes it;
        // letting go of Alt then changes nothing.
        let (_, tile) = *tiles.iter().find(|&&(id, _)| id == second).expect("a tile");
        let (x, y) = middle(tile);
        assert_eq!(desk.click(x, y), None);
        assert_eq!(desk.wm.switcher(), None);
        assert_eq!(desk.wm.focused(), Some(second));
        desk.key("AltLeft", false);
        assert_eq!(desk.wm.focused(), Some(second));
        let (_, tile) = *tiles.iter().find(|&&(id, _)| id == first).expect("a tile");
        desk.key("AltLeft", true);
        desk.tap("Tab");
        desk.click(middle(tile).0, middle(tile).1);
        assert_eq!(desk.wm.focused(), Some(first));
        assert!(
            !desk.wm.window(first).expect("open").is_minimized(),
            "restored"
        );

        // Letting go of Alt still picks the highlighted one.
        desk.key("AltLeft", false);
        desk.key("AltLeft", true);
        desk.tap("Tab");
        desk.tap("ArrowRight");
        desk.key("AltLeft", false);
        assert_eq!(desk.wm.focused(), Some(third));
        assert_idle(&mut desk);
    }

    // ---- The Control Center ------------------------------------------------

    /// 11 December 2026, a Friday.
    const TODAY: i64 = 20_798;

    impl Desk {
        fn clock(&self) -> (i32, i32) {
            middle(
                self.wm
                    .taskbar_layout()
                    .and_then(|layout| layout.clock)
                    .expect("clock"),
            )
        }

        /// Clicks the clock, which opens the Control Center on this month.
        fn open_control_center(&mut self) -> ControlCenterLayout {
            let (x, y) = self.clock();
            self.click(x, y);
            self.wm.control_center_layout().expect("open")
        }

        fn click_control(&mut self, part: ControlPart) -> Option<ShellAction> {
            let layout = self.wm.control_center_layout().expect("open");
            let (x, y) = middle(layout.part(part));
            self.move_to(x, y);
            self.click(x, y)
        }

        fn shown_month(&self) -> String {
            self.wm.control_center().expect("open").month().label()
        }

        fn chord(&mut self, modifiers: &[&str], code: &str) -> Option<ShellAction> {
            for modifier in modifiers {
                self.key(modifier, true);
            }
            let action = self.key(code, true);
            self.key(code, false);
            for modifier in modifiers.iter().rev() {
                self.key(modifier, false);
            }
            action
        }
    }

    fn calendar_desk(theme: Theme) -> Desk {
        let mut desk = Desk::new(theme);
        desk.wm
            .set_clock("09:41", "Friday, 11 December 2026", TODAY);
        desk
    }

    #[test]
    fn the_clock_toggles_the_control_center_at_the_right_just_off_the_taskbar() {
        let mut desk = calendar_desk(Theme::default());
        let (x, y) = desk.clock();
        desk.move_to(x, y);
        assert_eq!(desk.wm.cursor(), "pointer");
        let layout = desk.open_control_center();
        assert_eq!(desk.shown_month(), "December 2026");
        let work = desk.wm.work_area();
        assert_eq!(layout.card.right(), work.right() - MENU_MARGIN);
        assert_eq!(layout.card.bottom(), work.bottom() - MENU_MARGIN);
        assert_eq!(
            (layout.card.width(), layout.card.height()),
            CONTROL_CENTER_SIZE
        );
        assert!(
            layout
                .parts()
                .iter()
                .all(|(_, part)| layout.card.contains(part.x(), part.y()))
        );
        assert!(layout.settings.bottom() <= layout.card.bottom());
        assert_eq!(desk.wm.tooltip(), None, "the clock's tooltip gives way");

        // The second click closes it.
        desk.click(x, y);
        assert!(desk.wm.control_center().is_none());

        // Under a taskbar at the top.
        let mut desk = calendar_desk(Theme::Config(Box::new(ThemeConfig {
            taskbar: Some(TaskbarPosition::Top),
            ..ThemeConfig::default()
        })));
        let layout = desk.open_control_center();
        assert_eq!(layout.card.y(), desk.wm.work_area().y() + MENU_MARGIN);
    }

    #[test]
    fn a_press_off_it_escape_or_another_popover_closes_the_control_center() {
        let mut desk = calendar_desk(Theme::default());
        desk.wm.add_window("Browser");

        desk.open_control_center();
        assert_eq!(desk.down(10, 10), None, "the press goes on to the desktop");
        assert!(desk.wm.control_center().is_none());

        desk.open_control_center();
        desk.key("Escape", true);
        assert!(desk.wm.control_center().is_none());

        desk.open_control_center();
        let (x, y) = middle(desk.wm.taskbar_layout().expect("taskbar").launcher);
        desk.click(x, y);
        assert!(desk.wm.launcher_menu().is_some());
        assert!(desk.wm.control_center().is_none());
        desk.open_control_center();
        assert!(desk.wm.launcher_menu().is_none(), "only one is ever open");

        let bar = desk.wm.taskbar_layout().expect("taskbar").bar;
        desk.press(bar.x() + bar.width() / 2, bar.y() + 10, MouseButton::Right);
        assert!(desk.wm.context_menu().is_some());
        assert!(desk.wm.control_center().is_none());
        desk.key("Escape", true);

        desk.open_control_center();
        desk.chord(&["AltLeft"], "Tab");
        assert!(desk.wm.control_center().is_none());
    }

    #[test]
    fn the_calendar_steps_through_months_and_today_brings_this_one_back() {
        let mut desk = calendar_desk(Theme::default());
        desk.open_control_center();
        desk.click_control(ControlPart::NextMonth);
        assert_eq!(desk.shown_month(), "January 2027");
        desk.click_control(ControlPart::NextMonth);
        assert_eq!(desk.shown_month(), "February 2027");
        for _ in 0..4 {
            desk.click_control(ControlPart::PreviousMonth);
        }
        assert_eq!(desk.shown_month(), "October 2026");
        desk.click_control(ControlPart::Today);
        assert_eq!(desk.shown_month(), "December 2026");

        // A button acts on release over it: pressed and slid off, it is
        // let go.
        let layout = desk.wm.control_center_layout().expect("open");
        let (x, y) = middle(layout.part(ControlPart::NextMonth));
        desk.down(x, y);
        assert_eq!(desk.wm.pressed_control(), Some(ControlPart::NextMonth));
        desk.move_to(x, y + 100);
        assert_eq!(desk.wm.pressed_control(), None);
        desk.up(x, y + 100);
        assert_eq!(desk.shown_month(), "December 2026");
        assert!(desk.wm.control_center().is_some());
        assert_eq!(desk.wm.cursor(), "default", "over a day");
        desk.move_to(x, y);
        assert_eq!(desk.wm.cursor(), "pointer");
        assert_eq!(
            desk.wm.control_center().and_then(ControlCenter::hovered),
            Some(ControlPart::NextMonth)
        );
    }

    #[test]
    fn the_calendar_follows_the_clock_into_a_new_month() {
        let mut desk = calendar_desk(Theme::default());
        desk.open_control_center();
        desk.wm.take_damage();
        desk.wm
            .set_clock("09:42", "Friday, 11 December 2026", TODAY);
        assert!(
            desk.wm.take_damage().iter().all(|rect| rect.height() < 60),
            "the clock alone"
        );
        // 1 January 2027.
        desk.wm
            .set_clock("00:00", "Friday, 1 January 2027", TODAY + 21);
        assert_eq!(desk.shown_month(), "January 2027");
        assert_eq!(desk.wm.today(), TODAY + 21);
        let card = desk.wm.control_center_layout().expect("open").card;
        assert!(
            desk.wm
                .take_damage()
                .iter()
                .any(|rect| rect.contains(card.x(), card.y()))
        );

        // Open on another month, it stays there.
        desk.click_control(ControlPart::PreviousMonth);
        desk.wm
            .set_clock("00:00", "Saturday, 2 January 2027", TODAY + 22);
        assert_eq!(desk.shown_month(), "December 2026");
    }

    #[test]
    fn the_quick_controls_sit_side_by_side_and_switch_the_scheme_live() {
        let mut desk = calendar_desk(Theme::Mode(ColorScheme::Light));
        desk.open_control_center();
        assert_eq!(
            desk.click_control(ControlPart::Appearance),
            Some(ShellAction::SetColorScheme(ColorScheme::Dark))
        );
        desk.wm.set_theme(Theme::Mode(ColorScheme::Dark));
        assert!(
            desk.wm.control_center().is_some(),
            "it stays open, restyled"
        );
        assert_eq!(
            desk.click_control(ControlPart::Appearance),
            Some(ShellAction::SetColorScheme(ColorScheme::Light))
        );

        // Two equal buttons in one row, a gap between them.
        let layout = desk.wm.control_center_layout().expect("open");
        let (scheme, shot) = (
            layout.part(ControlPart::Appearance),
            layout.part(ControlPart::Screenshot),
        );
        let size = |rect: Rect| (rect.y(), rect.width(), rect.height());
        assert_eq!(size(scheme), size(shot));
        assert!(shot.x() > scheme.right());
    }

    #[test]
    fn the_open_control_center_runs_nothing_by_itself() {
        let mut desk = calendar_desk(Theme::default());
        desk.open_control_center();
        assert!(!desk.wm.has_active_animations());
        assert_idle(&mut desk);
        assert!(desk.wm.control_center().is_some());
    }

    // ---- Screenshots ---------------------------------------------------------

    #[test]
    fn print_screen_takes_the_whole_screen_at_once() {
        let mut desk = Desk::new(Theme::default());
        assert_eq!(
            desk.chord(&[], "PrintScreen"),
            Some(ShellAction::Screenshot(None))
        );
        assert!(!desk.wm.is_selecting_region());
    }

    #[test]
    fn the_control_centers_screenshot_closes_it_and_starts_a_region() {
        let mut desk = calendar_desk(Theme::default());
        desk.open_control_center();
        assert_eq!(desk.click_control(ControlPart::Screenshot), None);
        assert!(desk.wm.control_center().is_none());
        assert!(desk.wm.is_selecting_region());
        assert_eq!(desk.wm.cursor(), "crosshair");
    }

    #[test]
    fn ctrl_shift_4_selects_a_region_that_the_apps_beneath_never_see() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("Browser");
        let client = desk.wm.client_area(id).expect("client");
        let (x, y) = (client.x() + 20, client.y() + 20);
        assert_eq!(desk.move_to(x, y), Some(desk.to_app(id, x, y)));

        // The key, whichever character Shift makes it type.
        desk.key("ControlLeft", true);
        desk.key("ShiftLeft", true);
        assert_eq!(desk.key("Digit4", true), None);
        assert!(desk.wm.is_selecting_region());
        assert_eq!(desk.wm.cursor(), "crosshair");
        assert_eq!(desk.wm.take_damage(), [Rect::new_clamped(0, 0, 1280, 800)]);

        assert_eq!(desk.down(x, y), None);
        assert_eq!(desk.move_to(x + 200, y + 100), None);
        assert_eq!(
            desk.wm.region_selection(),
            Some(Rect::new_clamped(x, y, 200, 100))
        );
        let badge = desk.wm.region_badge(REGION_BADGE_MAX_WIDTH).expect("badge");
        assert_eq!(badge.y(), y + 100 + 8, "under the selection");
        assert_eq!(badge.right(), x + 200, "at its right edge");
        // Redrawn where it was and is, never the whole screen.
        desk.move_to(x + 220, y + 110);
        let damage = desk.wm.take_damage();
        assert!(damage.iter().all(|rect| rect.width() < 400), "{damage:?}");
        assert_eq!(
            desk.wm.handle_input(
                &InputEvent::Wheel {
                    x: 5,
                    y: 5,
                    dx: 0,
                    dy: 3,
                    continuous: false
                },
                desk.now
            ),
            None
        );

        assert_eq!(
            desk.up(x + 240, y + 120),
            Some(ShellAction::Screenshot(Some(Rect::new_clamped(
                x, y, 240, 120
            ))))
        );
        assert!(!desk.wm.is_selecting_region());
        assert_eq!(desk.wm.cursor(), "default", "over the window's app");
        // The releases of the keys the app saw pressed still reach it.
        assert_eq!(
            desk.key("ShiftLeft", false),
            Some(ShellAction::Key { window: id })
        );
        assert_eq!(
            desk.key("ControlLeft", false),
            Some(ShellAction::Key { window: id })
        );
        assert_eq!(desk.wm.take_damage(), [Rect::new_clamped(0, 0, 1280, 800)]);
    }

    #[test]
    fn a_region_is_kept_on_the_screen_and_its_badge_never_leaves_it() {
        let mut desk = Desk::new(Theme::default());
        desk.chord(&["ControlRight", "ShiftRight"], "Digit4");
        desk.down(1200, 700);
        desk.move_to(4000, 4000);
        assert_eq!(
            desk.wm.region_selection(),
            Some(Rect::new_clamped(1200, 700, 80, 100))
        );
        let badge = desk.wm.region_badge(REGION_BADGE_MAX_WIDTH).expect("badge");
        let screen = Rect::new_clamped(0, 0, 1280, 800);
        assert_eq!(badge.intersect(screen), Some(badge));
        assert!(badge.y() < 700, "over the selection, with no room under it");
        // Dragged up and left of where it started, it is the same.
        desk.move_to(1100, 600);
        assert_eq!(
            desk.wm.region_selection(),
            Some(Rect::new_clamped(1100, 600, 100, 100))
        );
        // Filling the screen, the badge is inside it.
        desk.move_to(0, 0);
        let badge = desk.wm.region_badge(REGION_BADGE_MAX_WIDTH).expect("badge");
        assert_eq!(badge.intersect(screen), Some(badge));
        assert_eq!(
            desk.up(0, 0),
            Some(ShellAction::Screenshot(Some(Rect::new_clamped(
                0, 0, 1200, 700
            ))))
        );
    }

    #[test]
    fn escape_a_secondary_press_or_a_slip_cancels_a_region_screenshot() {
        let mut desk = Desk::new(Theme::default());
        let start = |desk: &mut Desk| {
            desk.chord(&["ControlLeft", "ShiftLeft"], "Digit4");
            assert!(desk.wm.is_selecting_region());
        };

        start(&mut desk);
        desk.down(100, 100);
        desk.move_to(300, 300);
        assert_eq!(desk.key("Escape", true), None);
        assert!(!desk.wm.is_selecting_region());
        assert_eq!(desk.up(300, 300), None, "nothing taken");

        start(&mut desk);
        assert_eq!(desk.press(100, 100, MouseButton::Right), None);
        assert!(!desk.wm.is_selecting_region());

        start(&mut desk);
        desk.down(100, 100);
        desk.move_to(103, 140);
        assert_eq!(desk.up(103, 140), None, "under 4 pixels across");
        assert!(!desk.wm.is_selecting_region());

        // `PrintScreen` midway takes the whole screen, without the overlay.
        start(&mut desk);
        desk.down(100, 100);
        assert_eq!(
            desk.key("PrintScreen", true),
            Some(ShellAction::Screenshot(None))
        );
        assert!(!desk.wm.is_selecting_region());

        // Someone else taking over ends it.
        start(&mut desk);
        desk.wm.reset_input();
        assert!(!desk.wm.is_selecting_region());
        assert_eq!(desk.wm.cursor(), "default");
    }

    #[test]
    fn sliding_off_a_held_control_center_button_damages_and_updates_hover_on_release() {
        let mut desk = calendar_desk(Theme::default());
        desk.open_control_center();
        let layout = desk.wm.control_center_layout().expect("open");
        let shot = layout.part(ControlPart::Screenshot);
        let appearance = layout.part(ControlPart::Appearance);
        let (ax, ay) = (shot.x() + shot.width() / 2, shot.y() + shot.height() / 2);
        let (tx, ty) = (
            appearance.x() + appearance.width() / 2,
            appearance.y() + appearance.height() / 2,
        );

        desk.move_to(ax, ay);
        desk.down(ax, ay);
        assert_eq!(desk.wm.pressed_control(), Some(ControlPart::Screenshot));
        let _ = desk.wm.take_damage();

        // Sliding off the held button clears pressed state and queues popup damage.
        desk.move_to(tx, ty);
        assert_eq!(desk.wm.pressed_control(), None);
        assert!(
            !desk.wm.take_damage().is_empty(),
            "sliding off a held control button must redraw it"
        );

        // Releasing over another button takes no screenshot and refreshes
        // hover.
        assert_eq!(desk.up(tx, ty), None);
        assert_eq!(
            desk.wm.control_center().and_then(ControlCenter::hovered),
            Some(ControlPart::Appearance)
        );

        // Hiding the clock via live theme update swaps to the compact
        // Control Center button so audio and quick controls remain reachable.
        desk.wm.set_theme(Theme::Config(Box::new(ThemeConfig {
            clock: Some(false),
            ..ThemeConfig::default()
        })));
        let tray = desk
            .wm
            .taskbar_layout()
            .expect("taskbar")
            .clock
            .expect("control button");
        assert_eq!(tray.width(), BAR.item);
        assert!(desk.wm.control_center().is_some());
    }

    #[test]
    fn detached_buffer_does_not_recenter_existing_window_on_resize() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("X11 App");
        let buffer = Pixmap::new(200, 150).expect("buffer");
        assert!(desk.wm.commit_client_buffer(id, buffer, &[]));
        // Move window away from center, then simulate Xwayland surface detach.
        let moved = Rect::new_clamped(40, 40, 400, 300);
        desk.wm.set_rect(0, moved, Placement::Normal);
        desk.wm.clear_client_buffer(id);
        desk.wm.request_client_size(id, 420, 280);
        let after = desk.wm.window(id).expect("window").rect();
        assert_eq!((after.x(), after.y()), (40, 40));
    }

    #[test]
    fn task_preview_shrinks_to_stay_inside_short_viewports() {
        let mut desk = Desk::new(Theme::default());
        desk.wm.resize_viewport(800, 180);
        let id = desk.wm.add_window("Short");
        let button = desk
            .wm
            .taskbar_layout()
            .and_then(|layout| layout.task(Task::Windows(id)))
            .expect("button");
        let start = Instant::now();
        desk.wm.tick(start);
        desk.move_to(button.x() + 2, button.y() + 2);
        desk.wm.tick(start + Duration::from_secs(1));
        let preview = desk.wm.task_preview_layout().expect("preview fits");
        assert!(
            preview.card.y() >= MENU_MARGIN,
            "card y: {:?}",
            preview.card
        );
        assert!(
            preview.card.bottom() <= 180,
            "card bottom: {:?}",
            preview.card
        );
        let close = TaskPreviewLayout::close(preview.tiles[0].1);
        assert!(close.y() >= 0 && close.bottom() <= 180, "close: {close:?}");
    }

    #[test]
    fn control_center_keeps_quick_controls_on_screen_for_short_viewports() {
        // Medium-short viewport: day rows compress so calendar and controls all fit.
        let mut medium = Desk::new(Theme::default());
        medium.wm.resize_viewport(800, 480);
        let layout = medium.open_control_center();
        let work = medium.wm.work_area();
        assert_eq!(layout.card.intersect(work), Some(layout.card));
        let cal = layout.calendar.expect("calendar still fits compressed");
        assert!(cal.day_height < DAY_CELL.1);
        for part in [ControlPart::Appearance, ControlPart::Screenshot] {
            let rect = layout.part(part);
            assert_eq!(rect.intersect(work), Some(rect), "{part:?} on screen");
        }

        // Very short viewport (800x300): drops calendar grid so quick controls fit.
        let mut short = Desk::new(Theme::default());
        short.wm.resize_viewport(800, 300);
        let layout = short.open_control_center();
        let work = short.wm.work_area();
        assert_eq!(layout.card.intersect(work), Some(layout.card));
        assert!(layout.calendar.is_none());
        for part in [ControlPart::Appearance, ControlPart::Screenshot] {
            let rect = layout.part(part);
            assert_eq!(rect.intersect(work), Some(rect), "{part:?} on screen");
        }
        assert!(matches!(
            short.click_control(ControlPart::Appearance),
            Some(ShellAction::SetColorScheme(_))
        ));
    }

    // ---- Audio -------------------------------------------------------------

    /// A turn of the wheel at `x`, `y`: down for a positive `dy`.
    fn wheel_at(desk: &mut Desk, (x, y): (i32, i32), dy: i32) -> Option<ShellAction> {
        let (x, y) = Desk::point(x, y);
        desk.input(&InputEvent::Wheel {
            x,
            y,
            dx: 0,
            dy,
            continuous: false,
        })
    }

    impl Desk {
        /// Clicks the clock, which opens the Control Center, and returns
        /// its volume row.
        fn open_volume(&mut self) -> VolumeRow {
            let layout = self.wm.taskbar_layout().expect("taskbar");
            let (x, y) = middle(layout.clock.expect("the clock"));
            self.click(x, y);
            self.wm.control_center_layout().expect("open").volume
        }
    }

    #[test]
    fn the_control_centers_volume_row_sets_the_volume_with_its_slider_and_mute_button() {
        use crate::ui::icons::Glyph;
        let mut desk = desk_with_apps(Theme::default());
        assert_eq!((desk.wm.volume(), desk.wm.is_muted()), (100, false));
        assert_eq!(desk.wm.audio_glyph(), Glyph::VolumeHigh);
        let row = desk.open_volume();
        let card = desk.wm.control_center_layout().expect("open").card;
        assert_eq!(card.intersect(row.slider), Some(row.slider), "on the card");

        // A press on the track jumps there, and the slider follows the
        // pointer, off the card too, until let go.
        let track = row.track;
        let y = middle(track).1;
        assert_eq!(
            desk.down(track.x() + track.width() / 2, y),
            Some(ShellAction::SetAudio {
                muted: false,
                volume: 50
            })
        );
        assert!(desk.wm.is_dragging_volume());
        assert_eq!(
            desk.move_to(track.x() + track.width() / 4, y),
            Some(ShellAction::SetAudio {
                muted: false,
                volume: 25
            })
        );
        assert_eq!(
            desk.move_to(track.x() - 60, y - 100),
            Some(ShellAction::SetAudio {
                muted: false,
                volume: 0
            })
        );
        assert_eq!(desk.wm.audio_glyph(), Glyph::VolumeMuted, "silent at zero");
        assert_eq!(desk.up(track.x() - 60, y - 100), None);
        assert!(!desk.wm.is_dragging_volume());
        assert!(desk.wm.control_center().is_some(), "still open");

        // Turned back on at zero, it is heard at the last volume chosen.
        let mute = middle(row.mute);
        let press = |desk: &mut Desk| {
            let action = desk.down(mute.0, mute.1);
            desk.up(mute.0, mute.1);
            action
        };
        assert_eq!(
            press(&mut desk),
            Some(ShellAction::SetAudio {
                muted: false,
                volume: 25
            })
        );
        assert_eq!(desk.wm.audio_glyph(), Glyph::VolumeLow);
        assert_eq!(
            press(&mut desk),
            Some(ShellAction::SetAudio {
                muted: true,
                volume: 25
            })
        );
        assert_eq!(desk.wm.audio_glyph(), Glyph::VolumeMuted);
    }

    #[test]
    fn the_volume_row_shows_a_full_volume_whole_in_every_font_and_scale() {
        use crate::shell::text::TextRenderer;
        use crate::ui::draw::{BODY, Label, LabelCache, rgb};
        let mut desk = desk_with_apps(Theme::default());
        let column = desk.open_volume().percent.width();
        let room = PERCENT_ROOM;
        let ink = rgb(0, 0, 0);
        // The system font, as the shell draws with, and the bitmap one it
        // falls back to; drawn in its room as wide as with no limit, so
        // nothing of it is cut for an ellipsis. The system font's keeps to
        // its column, flush with the tiles' right edge.
        for (text, system) in [
            (TextRenderer::new(None), true),
            (TextRenderer::bitmap(), false),
        ] {
            let mut labels = LabelCache::new(text);
            for scale in [1, 2] {
                labels.set_scale(scale);
                let whole = labels
                    .get("100%", BODY.tabular(), ink, i32::MAX)
                    .map(Label::width);
                let shown = labels
                    .get("100%", BODY.tabular(), ink, room)
                    .map(Label::width);
                assert!(
                    whole.is_some_and(|width| width <= room),
                    "{whole:?} in {room}"
                );
                assert_eq!(shown, whole, "at {scale}x");
                if system {
                    assert!(
                        whole.is_some_and(|width| width <= column),
                        "{whole:?} in its column of {column}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_volume_thumb_lifts_as_it_is_held_and_settles_let_go_off_the_card() {
        let mut desk = desk_with_apps(Theme::default());
        let row = desk.open_volume();
        settle(&mut desk);
        let card = desk.wm.control_center_layout().expect("open").card;
        let hovered = |desk: &Desk| desk.wm.control_center().and_then(ControlCenter::hovered);

        // Pressed where the volume already is, nothing changes but the
        // thumb, drawn lifted at once.
        let (x, y) = (row.thumb_x(desk.wm.volume()), middle(row.track).1);
        desk.move_to(x, y);
        assert_eq!(hovered(&desk), Some(ControlPart::Volume));
        desk.wm.take_damage();
        assert_eq!(desk.down(x, y), None);
        assert!(redraws(&desk.wm.take_damage(), card));

        // Let go off the card, it is no longer lit, and drawn so.
        desk.move_to(x, card.y() - 100);
        desk.wm.take_damage();
        assert_eq!(desk.up(x, card.y() - 100), None);
        assert!(!desk.wm.is_dragging_volume());
        assert_eq!(hovered(&desk), None);
        assert!(redraws(&desk.wm.take_damage(), card));
    }

    #[test]
    fn keys_nudge_and_mute_the_volume_while_the_control_center_is_open_and_escape_closes_it() {
        use crate::ui::icons::Glyph;
        let mut desk = desk_with_apps(Theme::default());
        desk.open_volume();
        for _ in 0..15 {
            desk.tap("ArrowLeft");
        }
        assert_eq!(
            desk.tap("KeyM"),
            Some(ShellAction::SetAudio {
                muted: true,
                volume: 25
            })
        );

        // The arrows nudge it, up turning it back on; M mutes.
        assert_eq!(
            desk.tap("ArrowRight"),
            Some(ShellAction::SetAudio {
                muted: false,
                volume: 30
            })
        );
        assert_eq!(
            desk.tap("ArrowLeft"),
            Some(ShellAction::SetAudio {
                muted: false,
                volume: 25
            })
        );
        assert_eq!(
            desk.tap("KeyM"),
            Some(ShellAction::SetAudio {
                muted: true,
                volume: 25
            })
        );
        assert_eq!(
            desk.tap("KeyM"),
            Some(ShellAction::SetAudio {
                muted: false,
                volume: 25
            })
        );
        for _ in 0..20 {
            desk.tap("ArrowUp");
        }
        assert_eq!(
            (desk.wm.volume(), desk.wm.audio_glyph()),
            (100, Glyph::VolumeHigh)
        );
        assert_eq!(desk.tap("ArrowUp"), None, "no louder than full");

        // Escape closes it, and so do the button and a press off it.
        assert_eq!(desk.tap("Escape"), None);
        assert!(desk.wm.control_center().is_none());
        desk.open_volume();
        let layout = desk.wm.taskbar_layout().expect("taskbar");
        let clock = middle(layout.clock.expect("the clock"));
        desk.click(clock.0, clock.1);
        assert!(desk.wm.control_center().is_none(), "the clock closes it");
        desk.open_volume();
        desk.click(400, 300);
        assert!(desk.wm.control_center().is_none());
    }

    /// The Control Center's foot: opening it asks for the memory and
    /// processor in use once, which it then shows; they open Activity
    /// Monitor, and the gear opens Settings, each closing it.
    #[test]
    fn the_control_centers_footer_shows_the_load_read_as_it_opens_and_opens_apps() {
        let mut desk = calendar_desk(Theme::default());
        desk.open_control_center();
        assert_eq!(
            desk.wm.take_deferred_action(),
            Some(ShellAction::SampleSystemLoad)
        );
        assert_eq!(desk.wm.take_deferred_action(), None, "once");
        assert_eq!(desk.wm.system_load(), None);
        let card = desk.wm.control_center_layout().expect("open").card;
        desk.wm.take_damage();
        let load = SystemLoad { memory: 34, cpu: 4 };
        desk.wm.set_system_load(Some(load));
        assert_eq!(desk.wm.system_load(), Some(load));
        assert!(redraws(&desk.wm.take_damage(), card));
        desk.wm.set_system_load(Some(load));
        assert_eq!(desk.wm.take_damage(), [], "unchanged");

        assert_eq!(
            desk.click_control(ControlPart::Activity),
            Some(ShellAction::OpenActivityMonitor)
        );
        assert!(desk.wm.control_center().is_none());
        desk.open_control_center();
        assert_eq!(desk.wm.system_load(), None, "read again as it opens");
        assert_eq!(
            desk.click_control(ControlPart::Settings),
            Some(ShellAction::OpenSettings)
        );
        assert!(desk.wm.control_center().is_none());
    }

    /// The wheel over the Control Center's volume row nudges the sound:
    /// down keeps it muted, up turns it back on. The taskbar has no
    /// button of its own for it.
    #[test]
    fn the_wheel_over_the_volume_row_nudges_the_sound() {
        let mut desk = desk_with_apps(Theme::default());
        let layout = desk.wm.taskbar_layout().expect("taskbar");
        let clock = layout.clock.expect("clock");
        assert_eq!(
            wheel_at(&mut desk, middle(clock), 120),
            None,
            "the clock leaves the sound be"
        );
        let row = desk.open_volume();
        for (at, dy, muted, volume) in [
            (middle(row.slider), 120, false, 95),
            (middle(row.mute), -120, false, 100),
        ] {
            assert_eq!(
                wheel_at(&mut desk, at, dy),
                Some(ShellAction::SetAudio { muted, volume })
            );
        }
        assert_eq!(
            desk.tap("KeyM"),
            Some(ShellAction::SetAudio {
                muted: true,
                volume: 100
            })
        );
        assert_eq!(
            wheel_at(&mut desk, middle(row.percent), 120),
            Some(ShellAction::SetAudio {
                muted: true,
                volume: 95
            }),
            "down keeps it muted"
        );
        assert_eq!(
            wheel_at(&mut desk, middle(row.slider), -120),
            Some(ShellAction::SetAudio {
                muted: false,
                volume: 100
            }),
            "up turns it back on"
        );
    }

    /// The clock opens the Control Center, lit while it is open, and
    /// closes it again; the Start menu takes its place.
    #[test]
    fn the_clock_opens_and_closes_the_control_center() {
        let mut desk = calendar_desk(Theme::default());
        let clock = middle(
            desk.wm
                .taskbar_layout()
                .expect("taskbar")
                .clock
                .expect("clock"),
        );
        desk.click(clock.0, clock.1);
        assert!(desk.wm.control_center().is_some());
        desk.click(clock.0, clock.1);
        assert!(desk.wm.control_center().is_none());
        desk.click(clock.0, clock.1);
        let (x, y) = desk.launcher();
        desk.click(x, y);
        assert!(desk.wm.launcher_menu().is_some() && desk.wm.control_center().is_none());
    }

    #[test]
    fn popovers_rise_and_fade_in_sink_and_fade_out_and_let_presses_through_once_closed() {
        let mut desk = calendar_desk(Theme::default());
        let window = desk.wm.add_window("Doc");
        desk.wm.place(window, Placement::Maximized);
        settle(&mut desk);
        let rise = |desk: &Desk| {
            desk.wm
                .drawn_control_center()
                .map_or(0.0, |(_, _, rise)| rise)
        };

        let card = desk.open_control_center().card;
        let start = desk.now;
        assert!(desk.wm.tick(start), "it rises");
        desk.wm.tick(start + POPOVER_OPEN / 2);
        let midway = rise(&desk);
        assert!(midway > 0.0 && midway < 1.0, "{midway}");
        let offset = rise_offset(midway, desk.wm.popovers_from_above());
        assert!(
            offset > 0 && offset < POPOVER_RISE,
            "below its place: {offset}"
        );
        assert!(
            desk.wm
                .take_damage()
                .iter()
                .any(|rect| rect.contains(card.x(), card.bottom() + POPOVER_RISE - 1)),
            "the room it rises through"
        );
        desk.wm.tick(start + POPOVER_OPEN);
        assert!((rise(&desk) - 1.0).abs() < f32::EPSILON);
        assert!(
            !desk
                .wm
                .tick(start + POPOVER_OPEN + Duration::from_millis(1)),
            "at rest"
        );

        // Closed, a press where it was reaches the window under it at once,
        // while it sinks and fades out.
        desk.now = start + Duration::from_secs(1);
        assert_eq!(desk.tap("Escape"), None);
        let (x, y) = middle(card);
        assert_eq!(desk.down(x, y), Some(desk.to_app(window, x, y)));
        desk.up(x, y);
        let start = desk.now;
        assert!(desk.wm.tick(start), "it fades");
        desk.wm.tick(start + POPOVER_CLOSE / 2);
        let fading = rise(&desk);
        assert!(fading > 0.0 && fading < 1.0, "{fading}");
        desk.wm.take_damage();
        desk.wm.tick(start + POPOVER_CLOSE);
        assert!(desk.wm.drawn_control_center().is_none(), "let go");
        assert!(
            desk.wm
                .take_damage()
                .iter()
                .any(|rect| rect.contains(card.x(), card.y())),
            "where it was"
        );
        assert_idle(&mut desk);
    }

    // ---- Quick Look ----------------------------------------------------------

    /// A window that becomes Quick Look as its app names itself.
    fn quick_look(desk: &mut Desk, title: &str) -> WindowId {
        let id = desk.wm.add_window(title);
        desk.wm.set_app_id(id, crate::preview_app::APP_ID);
        id
    }

    #[test]
    fn quick_look_floats_centered_over_the_windows_with_no_button_or_switcher_tile() {
        let mut desk = desk_with_apps(Theme::default());
        let doc = desk.wm.add_window("Doc");
        let look = quick_look(&mut desk, "photo.png");
        let panel = desk.wm.window(look).expect("panel");
        assert!(panel.is_panel() && !panel.is_decorated(), "frameless");
        let (rect, work) = (panel.rect(), desk.wm.work_area());
        let (width, height) = crate::preview_app::WINDOW_SIZE;
        assert_eq!(
            (u32::try_from(rect.width()), u32::try_from(rect.height())),
            (Ok(width), Ok(height))
        );
        assert!((rect.x() - work.x() - (work.right() - rect.right())).abs() <= 1);
        assert!((rect.y() - work.y() - (work.bottom() - rect.bottom())).abs() <= 1);
        let pills: Vec<WindowId> = desk
            .wm
            .taskbar_layout()
            .expect("taskbar")
            .pills
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(pills, [doc], "no taskbar button");

        // It takes the focus, for Space and Escape; a window opened or
        // raised later takes it, under it.
        assert_eq!(desk.wm.focused(), Some(look), "it takes Space and Escape");
        let later = desk.wm.add_window("Later");
        assert_eq!(desk.wm.windows().last().map(Window::id), Some(look));
        assert_eq!(desk.wm.focused(), Some(later));
        desk.click(titlebar(desk.rect(doc)).0 - 200, titlebar(desk.rect(doc)).1);
        assert_eq!(desk.wm.windows().last().map(Window::id), Some(look));
        assert_eq!(desk.wm.focused(), Some(doc));

        // Alt+Tab passes it by; the logo arrows don't move it.
        desk.key("AltLeft", true);
        desk.tap("Tab");
        let (_, tiles) = desk.wm.switcher_layout().expect("switcher");
        let ids: Vec<WindowId> = tiles.into_iter().map(|(id, _)| id).collect();
        assert!(!ids.contains(&look) && ids.contains(&later) && ids.contains(&doc));
        desk.key("AltLeft", false);
        desk.wm.focus_window(look);
        desk.logo("ArrowUp");
        desk.logo("ArrowDown");
        let panel = desk.wm.window(look).expect("panel");
        assert_eq!((panel.rect(), panel.is_minimized()), (rect, false));
        // No resize edges either.
        desk.move_to(rect.x() - 2, rect.y() + rect.height() / 2);
        assert_eq!(desk.wm.cursor(), "default");
    }

    #[test]
    fn a_press_off_quick_look_focuses_what_it_hits_and_leaves_it_on_top() {
        let mut desk = Desk::new(Theme::default());
        let doc = desk.wm.add_window("Doc");
        let look = quick_look(&mut desk, "a.png");
        assert_eq!(desk.wm.take_deferred_action(), None);

        // A press on it is its app's.
        let (x, y) = middle(desk.rect(look));
        assert_eq!(desk.down(x, y), Some(desk.to_app(look, x, y)));
        desk.up(x, y);
        assert_eq!(desk.wm.take_deferred_action(), None);

        // A press off it focuses the window it hits, which takes its
        // presses; Quick Look stays open over it.
        let doc_rect = desk.rect(doc);
        let (x, y) = (doc_rect.x() + 20, doc_rect.bottom() - 20);
        assert!(!desk.rect(look).contains(x, y));
        assert_eq!(desk.down(x, y), Some(desk.to_app(doc, x, y)));
        desk.up(x, y);
        assert_eq!(desk.wm.take_deferred_action(), None);
        assert_eq!(desk.wm.focused(), Some(doc));
        assert_eq!(desk.wm.windows().last().map(Window::id), Some(look));

        // A press on it takes the focus back.
        let (x, y) = middle(desk.rect(look));
        desk.click(x, y);
        assert_eq!(desk.wm.focused(), Some(look));

        // A press on the desktop or the taskbar leaves it open too.
        let bar = desk.wm.taskbar_layout().expect("taskbar").bar;
        desk.click(bar.x() + 600, bar.y() + bar.height() / 2);
        let work = desk.wm.work_area();
        desk.click(work.right() - 10, work.bottom() - 10);
        assert_eq!(desk.wm.take_deferred_action(), None);

        // Another Quick Look closes the one open.
        let next = quick_look(&mut desk, "b.png");
        assert_eq!(
            desk.wm.take_deferred_action(),
            Some(ShellAction::Close(look))
        );
        assert!(desk.wm.remove_window(look));
        assert_eq!(desk.wm.focused(), Some(next));
    }

    #[test]
    fn alt_tab_from_quick_look_focuses_the_window_under_it_and_leaves_it_on_top() {
        let mut desk = Desk::new(Theme::default());
        let doc = desk.wm.add_window("Doc");
        let later = desk.wm.add_window("Later");
        let look = quick_look(&mut desk, "a.png");
        assert_eq!(desk.wm.take_deferred_action(), None);

        desk.key("AltLeft", true);
        desk.tap("Tab");
        desk.key("AltLeft", false);
        assert_eq!(desk.wm.take_deferred_action(), None);
        assert_eq!(desk.wm.focused(), Some(later));
        assert_eq!(desk.wm.windows().last().map(Window::id), Some(look));

        // On from there, as without it.
        desk.key("AltLeft", true);
        desk.tap("Tab");
        desk.key("AltLeft", false);
        assert_eq!(desk.wm.focused(), Some(doc));
        assert_eq!(desk.wm.windows().last().map(Window::id), Some(look));
    }

    #[test]
    fn quick_look_stays_visible_over_focused_window_in_borderless_chrome() {
        let theme = Theme::Config(Box::new(ThemeConfig {
            chrome: Some(WindowChrome::Borderless),
            ..ThemeConfig::default()
        }));
        let mut desk = Desk::new(theme);
        let doc = desk.wm.add_window("Doc");
        let look = quick_look(&mut desk, "a.png");
        assert_eq!(desk.wm.focused(), Some(look));
        let visible: Vec<WindowId> = desk.wm.visible_windows().map(Window::id).collect();
        assert_eq!(visible, vec![doc, look]);

        // Clicking outside Quick Look focuses the borderless window behind it
        // while keeping Quick Look visible and clickable on top.
        desk.down(5, 5);
        desk.up(5, 5);
        assert_eq!(desk.wm.focused(), Some(doc));
        let visible: Vec<WindowId> = desk.wm.visible_windows().map(Window::id).collect();
        assert_eq!(visible, vec![doc, look]);

        let rect = desk.wm.window(look).expect("quick look").rect();
        desk.down(rect.x() + 10, rect.y() + 10);
        desk.up(rect.x() + 10, rect.y() + 10);
        assert_eq!(desk.wm.focused(), Some(look));
    }

    #[test]
    fn show_desktop_closes_quick_look_and_one_still_closing_as_another_replaced_it() {
        let mut desk = Desk::new(Theme::default());
        desk.wm.add_window("Doc");
        let look = quick_look(&mut desk, "a.png");
        let next = quick_look(&mut desk, "b.png");
        assert_eq!(
            desk.wm.take_deferred_action(),
            Some(ShellAction::Close(look))
        );

        // The first hasn't gone yet when Show desktop comes: both close,
        // neither minimized.
        desk.logo("KeyD");
        let closed: Vec<ShellAction> =
            std::iter::from_fn(|| desk.wm.take_deferred_action()).collect();
        assert_eq!(closed, [ShellAction::Close(look), ShellAction::Close(next)]);
        assert!(!desk.wm.window(next).expect("still open").is_minimized());
    }

    #[test]
    fn quick_looks_app_can_neither_maximize_move_nor_resize_it() {
        let mut desk = Desk::new(Theme::default());
        desk.wm.add_window("Doc");
        let look = quick_look(&mut desk, "a.png");
        let rect = desk.rect(look);

        desk.wm.set_maximized(look, true);
        assert_eq!(
            (desk.rect(look), desk.placement(look)),
            (rect, Placement::Normal)
        );

        let (x, y) = middle(rect);
        desk.move_to(x, y);
        assert!(!desk.wm.begin_move(look));
        let corner =
            ResizeEdges::new(Some(Horizontal::Right), Some(Vertical::Bottom)).expect("a corner");
        assert!(!desk.wm.begin_resize(look, corner));
        desk.move_to(x + 120, y + 80);
        assert_eq!(desk.rect(look), rect, "still centered");
    }

    // ---- Pinned apps -----------------------------------------------------------

    #[test]
    fn a_pinned_icon_dragged_along_the_taskbar_moves_there_and_dropped_off_it_stays() {
        let mut desk = desk_with_desktop();
        desk.wm
            .set_desktop_layout(pinned_layout(&["calc", "editor", "files"]));
        settle(&mut desk);
        let pinned = desk.pinned();
        let (calc, files) = (pinned[0].1, pinned[2].1);
        let (x, y) = middle(calc);

        // Held but not moved past the threshold, nothing is carried.
        assert_eq!(desk.down(x, y), None);
        desk.move_to(x + DRAG_THRESHOLD - 1, y);
        assert_eq!(desk.wm.drag_ghost(), None);
        assert!(!desk.wm.pinned_dragged(0));

        desk.wm.take_damage();
        desk.move_to(files.right() - 4, y);
        let mark = desk.wm.taskbar_pin_mark().expect("marked");
        assert!(mark.x() > files.right(), "after Files");
        assert!(desk.wm.drag_ghost().is_some() && desk.wm.pinned_dragged(0));
        assert_eq!(desk.wm.cursor(), "grabbing");
        assert!(
            redraws(&desk.wm.take_damage(), calc),
            "it fades where it was"
        );
        assert_eq!(desk.up(files.right() - 4, y), None, "moved, not started");
        assert_eq!(desk.wm.pinned_apps(), ["editor", "files", "calc"]);
        assert_eq!(desk.wm.toast(), None, "moved, not pinned");
        assert!(!desk.wm.pinned_dragged(0) && desk.wm.taskbar_pin_mark().is_none());
        assert!(redraws(&desk.wm.take_damage(), calc));

        // Dropped off the taskbar or on its tray, it stays where it was.
        let first = middle(desk.pinned()[0].1);
        let clock = desk
            .wm
            .taskbar_layout()
            .expect("taskbar")
            .clock
            .expect("clock");
        for off in [
            (first.0 + 40, first.1 - 200),
            (clock.x() + 2, clock.y() + 2),
        ] {
            desk.down(first.0, first.1);
            desk.move_to(off.0, off.1);
            assert_eq!(desk.wm.taskbar_pin_mark(), None, "{off:?}");
            assert_eq!(desk.wm.cursor(), "no-drop");
            assert_eq!(desk.up(off.0, off.1), None);
            assert_eq!(desk.wm.pinned_apps(), ["editor", "files", "calc"]);
        }
        // Escape lets it go where it was.
        desk.down(first.0, first.1);
        desk.move_to(first.0 + 60, first.1);
        assert_eq!(desk.tap("Escape"), None);
        assert_eq!(desk.wm.drag_ghost(), None);
        assert_eq!(desk.up(first.0 + 60, first.1), None);
        assert_eq!(desk.wm.pinned_apps(), ["editor", "files", "calc"]);
        assert_idle(&mut desk);
    }

    #[test]
    fn size_limits_keep_compact_dialogs_centered_and_bounded() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("Install demo-app");
        desk.wm.set_size_limits(id, (460, 290), (460, 290));
        let work = desk.wm.work_area();
        let rect = desk.rect(id);
        assert_eq!(rect.width(), 460);
        assert_eq!(rect.height(), 290 + TITLEBAR_HEIGHT);
        assert_eq!(rect.x(), work.x() + (work.width() - 460) / 2);
        assert_eq!(
            rect.y(),
            work.y() + (work.height() - (290 + TITLEBAR_HEIGHT)) / 2
        );

        // Fixed-size dialogs omit Maximize, refuse resize, and don't snap.
        let win = desk.wm.window(id).expect("open");
        assert!(!win.is_resizable());
        assert!(!win.is_maximizable(work));
        let buttons = desk.wm.window_title_buttons(win, rect);
        assert_eq!(buttons.len(), 2);
        assert!(
            !buttons
                .iter()
                .any(|&(kind, _)| kind == TitleButton::Maximize)
        );
        assert!(!desk.wm.begin_resize(
            id,
            ResizeEdges {
                horizontal: Some(Horizontal::Right),
                vertical: None,
            }
        ));
        desk.wm.set_maximized(id, true);
        assert_eq!(
            desk.wm.window(id).expect("open").placement(),
            Placement::Normal
        );
        // Dragging to the top edge shows no snap preview.
        let title = (rect.x() + 80, rect.y() + TITLEBAR_HEIGHT / 2);
        desk.down(title.0, title.1);
        desk.move_to(title.0, work.y() + 2);
        assert_eq!(desk.wm.snap_preview(), None);
        desk.up(title.0, work.y() + 2);

        // A resizable bounded window honors both min and max on edge drag,
        // and lowering max_size demotes a maximized window cleanly.
        let resizable = desk.wm.add_window("Dialog");
        desk.wm.set_maximized(resizable, true);
        assert_eq!(
            desk.wm.window(resizable).expect("open").placement(),
            Placement::Maximized
        );
        desk.wm.set_size_limits(resizable, (400, 260), (520, 320));
        assert_eq!(
            desk.wm.window(resizable).expect("open").placement(),
            Placement::Normal,
            "demoted from maximized once max_size no longer fits work area"
        );
        let r = desk.rect(resizable);
        assert_eq!((r.width(), r.height()), (520, 320 + TITLEBAR_HEIGHT));
        let right_edge = (r.right() - 1, r.y() + r.height() / 2);
        desk.down(right_edge.0, right_edge.1);
        desk.move_to(right_edge.0 + 300, right_edge.1);
        assert_eq!(desk.rect(resizable).width(), 520, "clamped at max width");
        desk.move_to(right_edge.0 - 300, right_edge.1);
        assert_eq!(desk.rect(resizable).width(), 400, "clamped at min width");
        desk.up(right_edge.0 - 300, right_edge.1);

        // Huge client min_size never overflows or explodes on drag resize.
        let huge = desk.wm.add_window("Huge");
        desk.wm.set_size_limits(huge, (i32::MAX, i32::MAX), (0, 0));
        let hr = desk.rect(huge);
        let edge = (hr.right() - 1, hr.y() + hr.height() / 2);
        desk.down(edge.0, edge.1);
        desk.move_to(edge.0 + 10, edge.1);
        desk.up(edge.0 + 10, edge.1);
        assert!(desk.rect(huge).width() <= work.width().max(hr.width()) + 10);

        // Snapping refuses to squeeze a window narrower than its min_width.
        let wide = desk.wm.add_window("Wide");
        let half = work.width() / 2;
        desk.wm.set_size_limits(wide, (half + 80, 200), (0, 0));
        desk.wm.place(wide, Placement::SnappedLeft);
        assert_eq!(
            desk.wm.window(wide).expect("open").placement(),
            Placement::Normal,
            "half-screen snap narrower than min_width is refused"
        );
        desk.wm.set_maximized(wide, true);
        assert_eq!(
            desk.wm.window(wide).expect("open").placement(),
            Placement::Maximized,
            "full-screen maximize still fits"
        );

        // A regular window declaring only min_size keeps its cascaded origin.
        let regular = desk.wm.add_window("Files");
        let before = desk.rect(regular);
        desk.wm.set_size_limits(regular, (640, 400), (0, 0));
        assert_eq!(desk.rect(regular), before, "cascaded origin preserved");
    }

    #[test]
    fn reduced_motion_settles_windows_popovers_taskbar_and_toasts_without_extra_frames() {
        let theme = Theme::Config(Box::new(ThemeConfig {
            reduced_motion: Some(true),
            ..ThemeConfig::default()
        }));
        let mut desk = Desk::new(theme);
        let start = Instant::now();
        let id = desk.wm.add_window("App");
        assert!(!desk.wm.tick(start), "opening settles on the first tick");
        assert!(!desk.wm.has_active_animations());
        assert_eq!(
            desk.wm
                .window_motion(desk.wm.window(id).expect("open"))
                .opacity,
            1.0
        );

        // Maximizing and minimizing settle immediately with no active tweens.
        desk.wm.set_maximized(id, true);
        assert!(!desk.wm.tick(start + Duration::from_millis(16)));
        assert!(!desk.wm.has_active_animations());
        assert_eq!(
            desk.wm.frame_rect(desk.wm.window(id).expect("open")),
            desk.wm.work_area()
        );
        desk.wm.minimize(id);
        assert!(!desk.wm.tick(start + Duration::from_millis(32)));
        assert!(!desk.wm.has_active_animations());

        // Start menu open and close settle in one tick without fade frames.
        desk.wm.toggle_launcher_menu();
        assert!(!desk.wm.tick(start + Duration::from_millis(48)));
        assert!(!desk.wm.has_active_animations());
        desk.wm.toggle_launcher_menu();
        assert!(!desk.wm.tick(start + Duration::from_millis(64)));
        assert!(!desk.wm.has_active_animations());
        assert!(desk.wm.drawn_launcher_menu().is_none());

        // Toasts show at full opacity with no fade frames and wake only at TOAST_LIFE.
        let toast_at = start + Duration::from_millis(80);
        desk.wm.show_toast(ToastKind::Done, "Saved", toast_at);
        assert!(!desk.wm.tick(toast_at));
        assert!(!desk.wm.has_active_animations());
        assert_eq!(desk.wm.drawn_toast(), Some((ToastKind::Done, "Saved", 1.0)));
        assert_eq!(
            desk.wm.deadline(),
            Some(toast_at + TOAST_LIFE),
            "only wakes when the toast expires"
        );
        assert!(!desk.wm.tick(toast_at + TOAST_LIFE));
        assert_eq!(desk.wm.toast(), None);
    }

    #[test]
    fn locked_mode_and_taskbar_disable_desktop_controls() {
        let theme = Theme::Config(Box::new(ThemeConfig {
            locked: Some(true),
            mode: Some(ColorScheme::Dark),
            taskbar: Some(TaskbarPosition::Bottom),
            ..ThemeConfig::default()
        }));
        let mut desk = Desk::new(theme);
        assert!(desk.wm.locked().mode);
        assert!(desk.wm.locked().taskbar);

        // Control Center Appearance tile is not hoverable, clickable, or pointer-cursored.
        let clock = desk.wm.taskbar_layout().expect("bar").clock.expect("clock");
        desk.click(
            clock.x() + clock.width() / 2,
            clock.y() + clock.height() / 2,
        );
        let layout = desk.wm.control_center_layout().expect("control center");
        let tile = layout.part(ControlPart::Appearance);
        let (ax, ay) = (tile.x() + tile.width() / 2, tile.y() + tile.height() / 2);
        desk.move_to(ax, ay);
        assert_eq!(
            desk.wm.control_center().and_then(ControlCenter::hovered),
            None,
            "locked Appearance tile does not light up"
        );
        assert_eq!(desk.wm.cursor(), DEFAULT_CURSOR);
        assert_eq!(desk.click(ax, ay), None);
        desk.key("Escape", true);

        // Right-clicking the taskbar omits Taskbar position when locked.
        let bar = desk.wm.taskbar_bar().expect("bar");
        let (bx, by) = (bar.x() + bar.width() / 2, bar.y() + bar.height() / 2);
        desk.right_click((bx, by));
        let menu = desk.wm.context_menu().expect("taskbar menu");
        assert!(
            !menu
                .lines
                .iter()
                .any(|line| matches!(line, MenuLine::Item(MenuCommand::TaskbarPosition))),
            "Taskbar position is hidden when locked"
        );
    }

    #[test]
    fn toggling_reduced_motion_live_settles_in_flight_animations_and_restores_them() {
        let mut desk = Desk::new(Theme::default());
        let start = Instant::now();
        let id = desk.wm.add_window("App");
        assert!(desk.wm.tick(start), "opening animates normally");
        assert!(desk.wm.has_active_animations());

        // Enabling reduced motion mid-flight finishes in-flight animations immediately.
        desk.wm.set_theme(Theme::Config(Box::new(ThemeConfig {
            reduced_motion: Some(true),
            ..ThemeConfig::default()
        })));
        assert!(!desk.wm.has_active_animations());
        assert_eq!(
            desk.wm
                .window_motion(desk.wm.window(id).expect("open"))
                .opacity,
            1.0
        );
        assert!(!desk.wm.tick(start + Duration::from_millis(16)));

        // Turning reduced motion back off restores animations for subsequent transitions.
        desk.wm.set_theme(Theme::Config(Box::new(ThemeConfig {
            reduced_motion: Some(false),
            ..ThemeConfig::default()
        })));
        desk.wm.toggle_launcher_menu();
        assert!(
            desk.wm.tick(start + Duration::from_millis(32)),
            "Start menu animates again once reduced motion is turned off"
        );
        assert!(desk.wm.has_active_animations());
    }
}
