//! A classic stacking window manager: floating windows with
//! titlebars, a taskbar with a searchable Start menu, edge snapping,
//! `Alt+Tab` and the usual keyboard shortcuts, so a person taking over
//! finds their way at once.
//!
//! It owns layout and interaction only. It records exactly which screen
//! rectangles changed; [`super::ShellRenderer`] redraws just those.

use std::time::{Duration, Instant};

use hotseat_proto::{
    InputEvent, MouseButton, SeatMode, TaskbarPosition, Theme, WindowChrome, WindowControlsPosition,
};
use tiny_skia::Pixmap;

use super::text::clip_label;
use super::theme::ShellStyle;
use crate::apps::AppEntry;
use crate::damage::{DamageTracker, Rect};

/// Height of a window's titlebar.
pub const TITLEBAR_HEIGHT: i32 = 40;
/// Height of the taskbar.
pub const TASKBAR_HEIGHT: i32 = 48;
/// How far a window's drop shadow reaches past its frame.
pub const SHADOW_EXTENT: i32 = 36;
/// Width and height of a titlebar button, centered in the titlebar.
pub const BUTTON_WIDTH: i32 = 36;
pub const BUTTON_HEIGHT: i32 = 28;
/// The gap between the titlebar buttons and the frame's edge.
const BUTTON_MARGIN: i32 = 6;

/// Resize handles reach this far outside a window's frame...
const RESIZE_OUTSIDE: i32 = 6;
/// ...and this far inside it.
const RESIZE_INSIDE: i32 = 4;
/// Near a corner, this much of each edge resizes both ways.
const CORNER_GRAB: i32 = 16;
const MIN_WIDTH: i32 = 200;
const MIN_HEIGHT: i32 = TITLEBAR_HEIGHT + 64;
/// A window always keeps this much of its titlebar on the screen.
const KEEP_VISIBLE: i32 = 64;
/// Dragging the pointer this close to an edge of the work area snaps.
const SNAP_EDGE: i32 = 8;
/// A titlebar press becomes a drag after the pointer moves this far.
const DRAG_THRESHOLD: i32 = 4;
const DOUBLE_CLICK: Duration = Duration::from_millis(500);
const DOUBLE_CLICK_SLOP: i32 = 4;
const CASCADE_STEP: i32 = 32;
const CASCADE_SLOTS: i32 = 8;
const DEFAULT_WIDTH: i32 = 960;
const DEFAULT_HEIGHT: i32 = 640;
/// Taskbar parts: the launcher, as tall as every item, and the gap
/// between items.
const LAUNCHER_SIZE: i32 = 36;
const PILL_GAP: i32 = 4;
/// A window pill: its padding, its app tile and the gap after it.
pub const PILL_PADDING: i32 = 8;
pub const PILL_ICON: i32 = 20;
pub const PILL_ICON_GAP: i32 = 8;
/// A pill is as wide as its title needs, within these.
const PILL_MIN_WIDTH: i32 = 64;
const PILL_MAX_WIDTH: i32 = 168;
/// The narrowest a pill shrinks to when the taskbar is full.
const PILL_SMALLEST: i32 = 24;
/// What a pill allows per character of its title: a little over a
/// 12 pixel label's average advance, so short titles are never cut.
const PILL_CHAR_WIDTH: i32 = 7;
/// The status pill at the right: its padding, the mode dot (with its
/// halo), the gap between the dot and the clock, and the clock.
const STATUS_PADDING: i32 = 10;
const MODE_DOT: i32 = 12;
const STATUS_GAP: i32 = 10;
const CLOCK_WIDTH: i32 = 40;
/// `Alt+Tab` switcher tiles.
const SWITCHER_TILE_WIDTH: i32 = 176;
const SWITCHER_TILE_HEIGHT: i32 = 132;
const SWITCHER_PADDING: i32 = 16;
/// Keys whose press was forwarded to a window, so their release returns to
/// that same window and shell shortcuts never leak unpaired releases.
const MAX_FORWARDED_KEYS: usize = 32;
/// The Start menu: its width, its gap to the screen's and taskbar's
/// edges, its padding, and the most apps it lists at once.
const MENU_WIDTH: i32 = 320;
const MENU_MARGIN: i32 = 8;
const MENU_PADDING: i32 = 8;
/// Height of the Start menu's search box.
pub const MENU_SEARCH_HEIGHT: i32 = 36;
/// Height of one app in the Start menu.
pub const MENU_ROW_HEIGHT: i32 = 44;
const MENU_MAX_ROWS: usize = 8;
/// The longest search, in characters.
const MAX_QUERY_CHARS: usize = 64;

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
    /// A taskbar window pill.
    Pill(WindowId),
    /// The taskbar launcher.
    Launcher,
    /// The taskbar's status pill: the mode dot and the clock.
    Status,
}

/// What the shell asks of the compositor after an input event. Events the
/// shell used itself (chrome, taskbar, shortcuts) produce nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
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
    /// Start this app, chosen in the Start menu.
    LaunchApp(AppEntry),
}

/// One window.
#[derive(Debug)]
pub struct Window {
    id: WindowId,
    title: String,
    /// The frame as drawn now, titlebar included.
    rect: Rect,
    /// The floating frame to restore to.
    normal: Rect,
    placement: Placement,
    minimized: bool,
    buffer: Option<Pixmap>,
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

    /// The app's last committed pixels, premultiplied RGBA.
    #[must_use]
    pub const fn buffer(&self) -> Option<&Pixmap> {
        self.buffer.as_ref()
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

    /// The app's last committed pixels, premultiplied RGBA.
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
    /// The launcher button.
    pub launcher: Rect,
    /// One pill per window, in the order windows opened.
    pub pills: Vec<(WindowId, Rect)>,
    /// The pill holding the mode dot and the clock, when either is shown.
    pub status: Option<Rect>,
    /// The mode dot, when shown.
    pub mode_dot: Option<Rect>,
    /// The clock, when shown.
    pub clock: Option<Rect>,
}

/// The open Start menu.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LauncherMenu {
    /// What was typed to search the apps.
    pub query: String,
    /// The highlighted app, an index into [`LauncherMenu::matches`]; Enter
    /// starts it.
    pub selected: usize,
    /// The app under the pointer, an index into the matches too.
    pub hovered: Option<usize>,
    /// The first match listed, when there are more than fit.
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

/// An app's text the Start menu searches, in lower case, and the initial
/// its icon shows, worked out once when the apps are set.
#[derive(Debug)]
struct AppKey {
    name: String,
    comment: Option<String>,
    initial: String,
}

impl AppKey {
    fn new(app: &AppEntry) -> Self {
        Self {
            name: app.name.to_lowercase(),
            comment: app.comment.as_deref().map(str::to_lowercase),
            initial: app
                .name
                .chars()
                .take(1)
                .flat_map(char::to_uppercase)
                .collect(),
        }
    }

    /// Whether the lower-case `query` is in the name or description.
    fn matches(&self, query: &str) -> bool {
        query.is_empty()
            || self.name.contains(query)
            || self
                .comment
                .as_ref()
                .is_some_and(|comment| comment.contains(query))
    }
}

/// The Start menu's parts on the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LauncherMenuLayout {
    /// The whole card.
    pub card: Rect,
    /// The search box.
    pub search: Rect,
    /// Where the apps are listed, or that none match.
    pub list: Rect,
    /// The first match listed.
    first: usize,
    /// How many matches are listed.
    shown: usize,
}

impl LauncherMenuLayout {
    /// One row per app listed: its index among the matches, and where.
    pub fn rows(&self) -> impl Iterator<Item = (usize, Rect)> + use<> {
        let list = self.list;
        (self.first..self.first + self.shown)
            .zip(0..)
            .map(move |(index, row)| (index, Self::row_rect(list, row)))
    }

    /// Where the `index`th match is listed, if it is.
    #[must_use]
    pub fn row(&self, index: usize) -> Option<Rect> {
        let row = index
            .checked_sub(self.first)
            .filter(|&row| row < self.shown)?;
        Some(Self::row_rect(self.list, i32::try_from(row).ok()?))
    }

    /// The match listed at `x`, `y`.
    #[must_use]
    pub fn row_at(&self, x: i32, y: i32) -> Option<usize> {
        if !self.list.contains(x, y) {
            return None;
        }
        let row = usize::try_from((y - self.list.y()) / MENU_ROW_HEIGHT).ok()?;
        (row < self.shown).then_some(self.first + row)
    }

    fn row_rect(list: Rect, row: i32) -> Rect {
        Rect::new_clamped(
            list.x(),
            list.y() + row * MENU_ROW_HEIGHT,
            list.width(),
            MENU_ROW_HEIGHT,
        )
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Horizontal {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Vertical {
    Top,
    Bottom,
}

/// The edges a resize moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Edges {
    horizontal: Option<Horizontal>,
    vertical: Option<Vertical>,
}

impl Edges {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Resize(Edges),
    Button(TitleButton),
    Titlebar,
    Client,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hit {
    Menu,
    Overlay(WindowId),
    Launcher,
    Pill(WindowId),
    Status,
    Taskbar,
    Window(WindowId, Part),
    Desktop,
}

#[derive(Debug, Clone, Copy)]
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
        edges: Edges,
        from: Rect,
        start: (i32, i32),
    },
    /// A titlebar button is held down; it acts on release over it.
    Button(WindowId, TitleButton),
    /// A press in a window's client area: the app keeps the pointer, and
    /// gets every other press and release, until all its buttons are up,
    /// wherever the pointer goes.
    Client {
        id: WindowId,
        /// The buttons held, as [`button_bit`]s.
        buttons: u8,
    },
}

impl Drag {
    const fn window(self) -> WindowId {
        match self {
            Self::Move { id, .. }
            | Self::Resize { id, .. }
            | Self::Button(id, _)
            | Self::Client { id, .. } => id,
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

/// The desktop's windows, taskbar and interaction state.
#[derive(Debug)]
pub struct WindowManager {
    width: i32,
    height: i32,
    theme: Theme,
    style: ShellStyle,
    mode: SeatMode,
    /// Bottom to top.
    windows: Vec<Window>,
    /// Bottom to top, all above the windows and the taskbar.
    overlays: Vec<Overlay>,
    next_id: u32,
    damage: DamageTracker,
    pointer: (i32, i32),
    drag: Option<Drag>,
    hover: Option<Hover>,
    cursor: &'static str,
    snap_preview: Option<Rect>,
    switcher: Option<Switcher>,
    modifiers: Modifiers,
    /// Keys whose press was forwarded to an app, paired with the receiving window.
    forwarded_keys: Vec<(String, WindowId)>,
    last_click: Option<(Instant, (i32, i32), WindowId)>,
    clock: String,
    /// What the Start menu offers.
    apps: Vec<AppEntry>,
    /// What the Start menu searches, one per app.
    app_keys: Vec<AppKey>,
    launcher_menu: Option<LauncherMenu>,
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
            theme,
            mode,
            windows: Vec::new(),
            overlays: Vec::new(),
            next_id: 1,
            damage,
            pointer: (0, 0),
            drag: None,
            hover: None,
            cursor: DEFAULT_CURSOR,
            snap_preview: None,
            switcher: None,
            modifiers: Modifiers::default(),
            forwarded_keys: Vec::new(),
            last_click: None,
            clock: String::new(),
            apps: Vec::new(),
            app_keys: Vec::new(),
            launcher_menu: None,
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
    /// or only the focused one in borderless chrome.
    pub fn visible_windows(&self) -> impl Iterator<Item = &Window> {
        let focused = self.focused();
        let borderless = self.is_borderless();
        self.windows
            .iter()
            .filter(move |window| !window.minimized && (!borderless || Some(window.id) == focused))
    }

    /// The window with keyboard focus: the topmost one not minimized.
    #[must_use]
    pub fn focused(&self) -> Option<WindowId> {
        self.windows
            .iter()
            .rev()
            .find(|window| !window.minimized)
            .map(|window| window.id)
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

    /// The open `Alt+Tab` switcher.
    #[must_use]
    pub const fn switcher(&self) -> Option<&Switcher> {
        self.switcher.as_ref()
    }

    /// The clock's text.
    #[must_use]
    pub fn clock(&self) -> &str {
        &self.clock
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

    /// The capital the Start menu's icon for `apps()[app]` shows.
    #[must_use]
    pub fn app_initial(&self, app: usize) -> &str {
        self.app_keys
            .get(app)
            .map_or("", |key| key.initial.as_str())
    }

    /// The apps matching the Start menu's search, in the menu's order:
    /// those whose name or description holds it, ignoring case. All of
    /// them while the menu is closed or nothing is typed.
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
        match self.style.taskbar {
            TaskbarPosition::Hidden => full,
            TaskbarPosition::Bottom => {
                Rect::new_clamped(0, 0, self.width, self.height - TASKBAR_HEIGHT)
            }
            TaskbarPosition::Top => {
                Rect::new_clamped(0, TASKBAR_HEIGHT, self.width, self.height - TASKBAR_HEIGHT)
            }
        }
    }

    /// The area a window's app draws in.
    #[must_use]
    pub fn client_rect(&self, window: &Window) -> Rect {
        if self.is_borderless() {
            return window.rect;
        }
        let rect = window.rect;
        Rect::new_clamped(
            rect.x(),
            rect.y() + TITLEBAR_HEIGHT,
            rect.width(),
            rect.height() - TITLEBAR_HEIGHT,
        )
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
                frame.right() - BUTTON_MARGIN - (index + 1) * BUTTON_WIDTH
            } else {
                frame.x() + BUTTON_MARGIN + index * BUTTON_WIDTH
            };
            let y = frame.y() + (TITLEBAR_HEIGHT - BUTTON_HEIGHT) / 2;
            Rect::new_clamped(x, y, BUTTON_WIDTH, BUTTON_HEIGHT)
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

    /// Where a window's title goes, clear of the buttons: from 16 pixels
    /// in, or, with the buttons on the left, as wide on both sides so the
    /// title centers in the frame.
    #[must_use]
    pub fn title_area(&self, frame: Rect) -> Rect {
        const PADDING: i32 = 16;
        let buttons = BUTTON_MARGIN + 3 * BUTTON_WIDTH + 12;
        let (left, right) = match self.style.window_controls {
            WindowControlsPosition::Right => (PADDING, buttons),
            WindowControlsPosition::Left => (buttons, buttons),
            WindowControlsPosition::Hidden => (PADDING, PADDING),
        };
        Rect::new_clamped(
            frame.x() + left,
            frame.y(),
            frame.width() - left - right,
            TITLEBAR_HEIGHT,
        )
    }

    /// The taskbar, or `None` when it is hidden.
    fn taskbar_bar(&self) -> Option<Rect> {
        let y = match self.style.taskbar {
            _ if self.is_borderless() => return None,
            TaskbarPosition::Hidden => return None,
            TaskbarPosition::Bottom => self.height - TASKBAR_HEIGHT,
            TaskbarPosition::Top => 0,
        };
        Some(Rect::new_clamped(0, y, self.width, TASKBAR_HEIGHT))
    }

    /// The taskbar's launcher button, or `None` when the taskbar is hidden.
    fn launcher_rect(&self) -> Option<Rect> {
        self.taskbar_layout().map(|layout| layout.launcher)
    }

    /// The taskbar's parts, or `None` when it is hidden: the launcher and
    /// one pill per window centered as a group, and the status pill at the
    /// right. Hit testing and drawing both use it.
    #[must_use]
    pub fn taskbar_layout(&self) -> Option<TaskbarLayout> {
        let bar = self.taskbar_bar()?;
        let y = bar.y() + (TASKBAR_HEIGHT - LAUNCHER_SIZE) / 2;

        let (dot, clock) = (self.style.mode_indicator, self.style.clock);
        let content = match (dot, clock) {
            (true, true) => MODE_DOT + STATUS_GAP + CLOCK_WIDTH,
            (true, false) => MODE_DOT,
            (false, true) => CLOCK_WIDTH,
            (false, false) => 0,
        };
        let status = (content > 0).then(|| {
            let width = content + 2 * STATUS_PADDING;
            Rect::new_clamped(self.width - 8 - width, y, width, LAUNCHER_SIZE)
        });
        let mode_dot = status.filter(|_| dot).map(|status| {
            Rect::new_clamped(
                status.x() + STATUS_PADDING,
                y + (LAUNCHER_SIZE - MODE_DOT) / 2,
                MODE_DOT,
                MODE_DOT,
            )
        });
        let clock = status.filter(|_| clock).map(|status| {
            Rect::new_clamped(
                status.right() - STATUS_PADDING - CLOCK_WIDTH,
                y,
                CLOCK_WIDTH,
                LAUNCHER_SIZE,
            )
        });

        let mut windows: Vec<&Window> = self.windows.iter().collect();
        windows.sort_unstable_by_key(|window| window.id);
        let right = status.map_or(self.width, Rect::x) - 8;
        let count = i32::try_from(windows.len()).unwrap_or(i32::MAX);
        let room = right - 8 - LAUNCHER_SIZE - PILL_GAP.saturating_mul(count);
        let wanted: Vec<i32> = windows
            .iter()
            .map(|window| pill_width(&window.title))
            .collect();
        // When they don't all fit, every pill shrinks to the same share.
        let share = if wanted.iter().sum::<i32>() > room {
            room / count.max(1)
        } else {
            PILL_MAX_WIDTH
        };
        let widths: Vec<i32> = if share < PILL_SMALLEST {
            Vec::new()
        } else {
            wanted.iter().map(|&width| width.min(share)).collect()
        };
        let total = LAUNCHER_SIZE + widths.iter().map(|width| PILL_GAP + width).sum::<i32>();
        let mut x = ((self.width - total) / 2).min(right - total).max(8);
        let launcher = Rect::new_clamped(x, y, LAUNCHER_SIZE, LAUNCHER_SIZE);
        x = launcher.right() + PILL_GAP;
        let pills = windows
            .iter()
            .zip(widths)
            .map(|(window, width)| {
                let pill = Rect::new_clamped(x, y, width, LAUNCHER_SIZE);
                x += width + PILL_GAP;
                (window.id, pill)
            })
            .collect();
        Some(TaskbarLayout {
            bar,
            launcher,
            pills,
            status,
            mode_dot,
            clock,
        })
    }

    /// The open Start menu's parts, centered just off the taskbar, or
    /// `None` when it is closed. Hit testing and drawing both use it.
    #[must_use]
    pub fn launcher_menu_layout(&self) -> Option<LauncherMenuLayout> {
        let menu = self.launcher_menu.as_ref()?;
        let bar = self.taskbar_bar()?;
        let matches = menu.matches.len();
        let shown = self.menu_rows(matches);
        let width = MENU_WIDTH.min(self.width - 2 * MENU_MARGIN);
        let list_height = i32::try_from(shown.max(1)).unwrap_or(1) * MENU_ROW_HEIGHT;
        let height = MENU_SEARCH_HEIGHT + list_height + 3 * MENU_PADDING;
        // On a screen too short for it, it keeps its top on the screen.
        let y = if bar.y() == 0 {
            bar.bottom() + MENU_MARGIN
        } else {
            (bar.y() - MENU_MARGIN - height).max(0)
        };
        let card = Rect::new_clamped(((self.width - width) / 2).max(0), y, width, height);
        let inner = card.width() - 2 * MENU_PADDING;
        let search = Rect::new_clamped(
            card.x() + MENU_PADDING,
            card.y() + MENU_PADDING,
            inner,
            MENU_SEARCH_HEIGHT,
        );
        let list = Rect::new_clamped(
            search.x(),
            search.bottom() + MENU_PADDING,
            inner,
            list_height,
        );
        Some(LauncherMenuLayout {
            card,
            search,
            list,
            first: menu.first,
            shown: shown.min(matches.saturating_sub(menu.first)),
        })
    }

    /// How many of `matches` apps the Start menu lists at once: up to
    /// [`MENU_MAX_ROWS`], as many as fit in the work area.
    fn menu_rows(&self, matches: usize) -> usize {
        let room =
            self.work_area().height() - 2 * MENU_MARGIN - MENU_SEARCH_HEIGHT - 3 * MENU_PADDING;
        let fit = usize::try_from(room / MENU_ROW_HEIGHT).unwrap_or(0);
        matches.min(MENU_MAX_ROWS).min(fit)
    }

    /// The `Alt+Tab` card and one tile per window, or `None` when closed.
    #[must_use]
    pub fn switcher_layout(&self) -> Option<(Rect, Vec<(WindowId, Rect)>)> {
        let switcher = self.switcher.as_ref()?;
        let count = i32::try_from(switcher.order.len()).ok()?.max(1);
        let max_card = self.width - 64;
        let tile_width =
            ((max_card - SWITCHER_PADDING * (count + 1)) / count).clamp(24, SWITCHER_TILE_WIDTH);
        let card_width = tile_width * count + SWITCHER_PADDING * (count + 1);
        let card_height = SWITCHER_TILE_HEIGHT + 2 * SWITCHER_PADDING;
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
                let tile = Rect::new_clamped(
                    x,
                    card.y() + SWITCHER_PADDING,
                    tile_width,
                    SWITCHER_TILE_HEIGHT,
                );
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

    /// Opens a window, cascaded from the last, focused and on top.
    pub fn add_window(&mut self, title: impl Into<String>) -> WindowId {
        let id = self.next_id();
        let work = self.work_area();
        let slot = i32::try_from(self.windows.len()).unwrap_or(0) % CASCADE_SLOTS;
        let width = DEFAULT_WIDTH.min(work.width() - 2 * 48).max(MIN_WIDTH);
        let height = DEFAULT_HEIGHT.min(work.height() - 2 * 48).max(MIN_HEIGHT);
        let normal = Rect::new_clamped(
            work.x() + 48 + slot * CASCADE_STEP,
            work.y() + 48 + slot * CASCADE_STEP,
            width,
            height,
        );
        self.windows.push(Window {
            id,
            title: label(title),
            rect: normal,
            normal,
            placement: Placement::Normal,
            minimized: false,
            buffer: None,
        });
        self.relayout();
        self.damage_all_windows_and_taskbar();
        id
    }

    /// Sizes a floating window so its app draws `width` by `height`, as
    /// an X11 app asks, within the work area and the smallest frame.
    /// Maximized and snapped windows, and borderless chrome, keep their
    /// size.
    pub fn request_client_size(&mut self, id: WindowId, width: i32, height: i32) {
        if self.is_borderless() {
            return;
        }
        let Some(index) = self.index(id) else {
            return;
        };
        let rect = self.windows[index].rect;
        if self.windows[index].placement != Placement::Normal {
            return;
        }
        let work = self.work_area();
        let width = between(width, MIN_WIDTH, work.width());
        let height = between(
            height.saturating_add(TITLEBAR_HEIGHT),
            MIN_HEIGHT,
            work.height(),
        );
        let rect = Rect::new_clamped(
            between(
                rect.x(),
                work.x() - width + KEEP_VISIBLE,
                work.right() - KEEP_VISIBLE,
            ),
            rect.y(),
            width,
            height,
        );
        self.set_rect(index, rect, Placement::Normal);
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
        // The taskbar's pills move, so no hover stays where it was.
        self.clear_hover();
        let window = self.windows.remove(index);
        self.damage_frame(window.rect);
        if let Some(switcher) = &mut self.switcher {
            switcher.order.retain(|&other| other != id);
            switcher.selected = switcher
                .selected
                .min(switcher.order.len().saturating_sub(1));
            if switcher.order.is_empty() {
                self.switcher = None;
            }
            self.damage.add_all();
        }
        self.cancel_drag_of(id);
        self.forwarded_keys.retain(|(_, owner)| *owner != id);
        self.damage_focus_and_taskbar();
        true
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
        self.damage_taskbar();
        if self.switcher.is_some() {
            self.damage_switcher();
        }
    }

    /// Takes a window's new pixels: premultiplied RGBA, drawn from the
    /// client area's top-left corner. `damage` is what changed, in buffer
    /// pixels; empty means all of it. Only the visible part of that is
    /// damaged on the screen.
    pub fn commit_client_buffer(&mut self, id: WindowId, buffer: Pixmap, damage: &[Rect]) -> bool {
        let Some(index) = self.index(id) else {
            return self.commit_overlay_buffer(id, buffer, damage);
        };
        let visible = self.visible_windows().any(|window| window.id == id);
        let client = self.client_rect(&self.windows[index]);
        let window = &mut self.windows[index];
        let resized = window
            .buffer
            .as_ref()
            .is_none_or(|old| old.width() != buffer.width() || old.height() != buffer.height());
        window.buffer = Some(buffer);
        if self.switcher.is_some() {
            self.damage_switcher();
        }
        if !visible {
            return true;
        }
        if resized || damage.is_empty() {
            self.damage.add(client);
        } else {
            for rect in damage {
                if let Some(rect) = rect.translate(client.x(), client.y()).intersect(client) {
                    self.damage.add(rect);
                }
            }
        }
        true
    }

    /// Drops a window's pixels after its app took them away, keeping its
    /// frame, place and state; `false` when it had none.
    pub fn clear_client_buffer(&mut self, id: WindowId) -> bool {
        let Some(index) = self.index(id) else {
            return false;
        };
        let visible = self.visible_windows().any(|window| window.id == id);
        let client = self.client_rect(&self.windows[index]);
        if self.windows[index].buffer.take().is_none() {
            return false;
        }
        if self.switcher.is_some() {
            self.damage_switcher();
        }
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
        self.relayout();
        self.damage.add_all();
    }

    /// Updates the taskbar's mode dot.
    pub fn set_mode(&mut self, mode: SeatMode) {
        if self.mode != mode {
            self.mode = mode;
            if let Some(dot) = self.taskbar_layout().and_then(|layout| layout.mode_dot) {
                self.damage.add(dot);
            }
        }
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

    /// Maximizes or restores a window, as its app asked.
    pub fn set_maximized(&mut self, id: WindowId, maximized: bool) {
        let Some(placement) = self.window(id).map(|window| window.placement) else {
            return;
        };
        if maximized && placement != Placement::Maximized {
            self.place(id, Placement::Maximized);
        } else if !maximized && placement == Placement::Maximized {
            self.place(id, Placement::Normal);
        }
    }

    /// Whether a window's frame is being dragged to a new size.
    #[must_use]
    pub fn is_resizing(&self, id: WindowId) -> bool {
        matches!(self.drag, Some(Drag::Resize { id: resized, .. }) if resized == id)
    }

    /// Sets what the Start menu offers, in its order.
    pub fn set_apps(&mut self, apps: Vec<AppEntry>) {
        self.damage_menu_card();
        self.app_keys = apps.iter().map(AppKey::new).collect();
        self.apps = apps;
        self.find_matches();
        if let Some(menu) = &mut self.launcher_menu {
            menu.hovered = None;
        }
        self.keep_selection_listed();
        self.damage_menu_card();
    }

    /// Forgets held buttons, keys, drags, the switcher and the Start menu,
    /// when someone else takes over the Seat mid-gesture.
    pub fn reset_input(&mut self) {
        if self.switcher.take().is_some() {
            self.damage.add_all();
        }
        self.close_launcher_menu();
        if let Some(Drag::Button(id, button)) = self.drag {
            self.damage_button(id, button);
        }
        self.drag = None;
        self.set_snap_preview(None);
        self.clear_hover();
        self.modifiers = Modifiers::default();
        self.forwarded_keys.clear();
        self.last_click = None;
    }

    /// Updates the taskbar clock, such as `14:05`.
    pub fn set_clock(&mut self, text: impl Into<String>) {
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
        self.relayout();
    }

    fn clear_chrome_interaction(&mut self) {
        // What the pointer, a drag, the switcher or the Start menu pointed
        // at moved or is gone. An app keeps the pointer it holds.
        self.switcher = None;
        self.launcher_menu = None;
        self.snap_preview = None;
        self.hover = None;
        self.cursor = DEFAULT_CURSOR;
        if !matches!(self.drag, Some(Drag::Client { .. })) {
            self.drag = None;
        }
    }

    /// Returns what changed since the last call: empty when idle.
    pub fn take_damage(&mut self) -> Vec<Rect> {
        self.damage.take()
    }

    // ---- Input -----------------------------------------------------------

    /// Handles one viewer or agent input event at `now`.
    pub fn handle_input(&mut self, event: &InputEvent, now: Instant) -> Option<ShellAction> {
        match event {
            InputEvent::PointerMove { x, y } => self.pointer_move(i32::from(*x), i32::from(*y)),
            InputEvent::PointerDown { x, y, button } => {
                self.pointer_down(i32::from(*x), i32::from(*y), *button, now)
            }
            InputEvent::PointerUp { x, y, button } => {
                self.pointer_up(i32::from(*x), i32::from(*y), *button)
            }
            InputEvent::Wheel { x, y, .. } => self.forward_pointer(i32::from(*x), i32::from(*y)),
            InputEvent::KeyDown { keysym, code } => self.key_down(code, *keysym),
            InputEvent::KeyUp { code, .. } => self.key_up(code),
        }
    }

    fn pointer_move(&mut self, x: i32, y: i32) -> Option<ShellAction> {
        self.pointer = (x, y);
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
            Some(Drag::Button(..)) => None,
            Some(Drag::Client { id, .. }) => self.pointer_action(id, x, y),
            None => {
                let hit = self.hit_test(x, y);
                self.update_hover(hit);
                self.hover_menu_row(x, y);
                match hit {
                    Hit::Window(id, Part::Client) | Hit::Overlay(id) => {
                        self.pointer_action(id, x, y)
                    }
                    _ => None,
                }
            }
        }
    }

    fn pointer_down(
        &mut self,
        x: i32,
        y: i32,
        button: MouseButton,
        now: Instant,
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
        let hit = self.hit_test(x, y);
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
        if button != MouseButton::Left {
            return None;
        }
        match hit {
            Hit::Launcher => {
                self.toggle_launcher_menu();
                None
            }
            Hit::Pill(id) => {
                self.click_pill(id);
                None
            }
            Hit::Menu
            | Hit::Status
            | Hit::Taskbar
            | Hit::Desktop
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
                let double = self.last_click.take().is_some_and(|(at, (cx, cy), last)| {
                    last == id
                        && now.saturating_duration_since(at) <= DOUBLE_CLICK
                        && (cx - x).abs() <= DOUBLE_CLICK_SLOP
                        && (cy - y).abs() <= DOUBLE_CLICK_SLOP
                });
                if double {
                    self.toggle_maximize(id);
                } else {
                    self.last_click = Some((now, (x, y), id));
                    let rect = self.window(id)?.rect;
                    self.drag = Some(Drag::Move {
                        id,
                        grab: (x - rect.x(), y - rect.y()),
                        start: (x, y),
                        moved: false,
                    });
                }
                None
            }
        }
    }

    fn pointer_up(&mut self, x: i32, y: i32, button: MouseButton) -> Option<ShellAction> {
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
                let hit = self.hit_test(x, y);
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
        let action = match self.drag.take() {
            Some(Drag::Move { id, .. }) => {
                if let Some(target) = self.snap_preview {
                    self.set_snap_preview(None);
                    let placement = self.snap_placement(target);
                    self.place(id, placement);
                }
                None
            }
            Some(Drag::Resize { .. } | Drag::Client { .. }) | None => None,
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
        let hit = self.hit_test(x, y);
        self.update_hover(hit);
        action
    }

    fn forward_pointer(&self, x: i32, y: i32) -> Option<ShellAction> {
        match self.drag {
            Some(Drag::Client { id, .. }) => self.pointer_action(id, x, y),
            Some(_) => None,
            None => match self.hit_test(x, y) {
                Hit::Window(id, Part::Client) | Hit::Overlay(id) => self.pointer_action(id, x, y),
                _ => None,
            },
        }
    }

    fn pointer_action(&self, id: WindowId, x: i32, y: i32) -> Option<ShellAction> {
        let client = self.client_area(id)?;
        Some(ShellAction::Pointer {
            window: id,
            x: x - client.x(),
            y: y - client.y(),
        })
    }

    fn key_down(&mut self, code: &str, keysym: u32) -> Option<ShellAction> {
        self.modifiers.update(code, true);
        // The open Start menu takes every key; none reaches a window.
        if self.launcher_menu.is_some() {
            return self.menu_key(code, keysym);
        }
        if self.is_borderless() {
            return self.forward_key_down(code);
        }
        let focused = self.focused();
        match code {
            "Tab" if self.modifiers.alt.held() => {
                self.cycle_switcher();
                None
            }
            "Escape" if self.switcher.is_some() => {
                self.switcher = None;
                self.damage.add_all();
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
        if alt_released && let Some(switcher) = self.switcher.take() {
            self.damage.add_all();
            if let Some(&id) = switcher.order.get(switcher.selected) {
                self.raise(id);
            }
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
        if let Some(layout) = self.taskbar_layout()
            && layout.bar.contains(x, y)
        {
            if layout.launcher.contains(x, y) {
                return Hit::Launcher;
            }
            if layout.status.is_some_and(|status| status.contains(x, y)) {
                return Hit::Status;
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
                return Hit::Window(window.id, part);
            }
        }
        Hit::Desktop
    }

    fn window_part(&self, window: &Window, x: i32, y: i32) -> Option<Part> {
        let rect = window.rect;
        if self.is_borderless() {
            return rect.contains(x, y).then_some(Part::Client);
        }
        if window.placement == Placement::Normal
            && rect.outset(RESIZE_OUTSIDE).contains(x, y)
            && let Some(edges) = resize_edges(rect, x, y)
        {
            return Some(Part::Resize(edges));
        }
        if !rect.contains(x, y) {
            return None;
        }
        if y >= rect.y() + TITLEBAR_HEIGHT {
            return Some(Part::Client);
        }
        let button = self
            .title_buttons(rect)
            .into_iter()
            .flatten()
            .find(|(_, area)| area.contains(x, y));
        Some(button.map_or(Part::Titlebar, |(button, _)| Part::Button(button)))
    }

    fn update_hover(&mut self, hit: Hit) {
        let hover = match hit {
            Hit::Launcher => Some(Hover::Launcher),
            Hit::Pill(id) => Some(Hover::Pill(id)),
            Hit::Status => Some(Hover::Status),
            Hit::Window(id, Part::Button(button)) => Some(Hover::Button(id, button)),
            _ => None,
        };
        self.cursor = match hit {
            Hit::Window(_, Part::Resize(edges)) => edges.cursor(),
            _ => DEFAULT_CURSOR,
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

    fn hover_rect(&self, hover: Hover) -> Option<Rect> {
        match hover {
            Hover::Launcher => self.taskbar_layout().map(|layout| layout.launcher),
            Hover::Status => self.taskbar_layout()?.status,
            Hover::Pill(id) => self
                .taskbar_layout()?
                .pills
                .into_iter()
                .find(|&(pill, _)| pill == id)
                .map(|(_, rect)| rect),
            Hover::Button(id, button) => self.button_rect(id, button),
        }
    }

    fn button_rect(&self, id: WindowId, button: TitleButton) -> Option<Rect> {
        self.title_buttons(self.window(id)?.rect)?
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
        if self.switcher.is_some() {
            self.damage_switcher();
            self.switcher = None;
        }
        self.launcher_menu = Some(LauncherMenu::default());
        self.find_matches();
        self.damage_menu_card();
        self.damage_launcher();
    }

    fn close_launcher_menu(&mut self) {
        if self.launcher_menu.is_some() {
            self.damage_menu_card();
            self.launcher_menu = None;
            self.damage_launcher();
        }
    }

    /// Finds the apps matching the open Start menu's search again.
    fn find_matches(&mut self) {
        let Some(menu) = &mut self.launcher_menu else {
            return;
        };
        let query = menu.query.to_lowercase();
        menu.matches.clear();
        menu.matches.extend(
            self.app_keys
                .iter()
                .enumerate()
                .filter(|(_, key)| key.matches(&query))
                .map(|(app, _)| app),
        );
    }

    /// Keeps the highlighted app among the matches and listed.
    fn keep_selection_listed(&mut self) {
        let Some(matches) = self.launcher_menu.as_ref().map(|menu| menu.matches.len()) else {
            return;
        };
        let shown = self.menu_rows(matches).max(1);
        if let Some(menu) = &mut self.launcher_menu {
            menu.selected = menu.selected.min(matches.saturating_sub(1));
            menu.hovered = menu.hovered.filter(|&index| index < matches);
            menu.first = menu
                .first
                .min(menu.selected)
                .max((menu.selected + 1).saturating_sub(shown));
        }
    }

    /// Redraws the open Start menu's card and shadow.
    fn damage_menu_card(&mut self) {
        if let Some(layout) = self.launcher_menu_layout() {
            self.damage_card(layout.card);
        }
    }

    /// Redraws a Start menu `card` and its shadow, which reaches onto the
    /// taskbar: with the whole bar when it touches it, as a damage edge
    /// across the launcher's and pills' rounded corners would draw them a
    /// shade off.
    fn damage_card(&mut self, card: Rect) {
        let area = card.outset(SHADOW_EXTENT);
        self.damage.add(area);
        if let Some(bar) = self.taskbar_bar()
            && area.intersect(bar).is_some()
        {
            self.damage.add(bar);
        }
    }

    /// Redraws the launcher, whose look follows the Start menu.
    fn damage_launcher(&mut self) {
        if let Some(launcher) = self.launcher_rect() {
            self.damage.add(launcher);
        }
    }

    fn hover_menu_row(&mut self, x: i32, y: i32) {
        let Some(layout) = self.launcher_menu_layout() else {
            return;
        };
        let hovered = layout.row_at(x, y);
        let Some(menu) = &mut self.launcher_menu else {
            return;
        };
        if menu.hovered == hovered {
            return;
        }
        let old = std::mem::replace(&mut menu.hovered, hovered);
        for index in [old, hovered].into_iter().flatten() {
            if let Some(row) = layout.row(index) {
                self.damage.add(row);
            }
        }
    }

    /// A press on the open Start menu: an app starts with the primary
    /// button; anywhere else on it, nothing happens, and nothing behind it
    /// gets the press.
    fn press_menu(&mut self, x: i32, y: i32, button: MouseButton) -> Option<ShellAction> {
        if button != MouseButton::Left {
            return None;
        }
        let index = self.launcher_menu_layout()?.row_at(x, y)?;
        self.launch_match(index)
    }

    /// Closes the Start menu and starts its `index`th match.
    fn launch_match(&mut self, index: usize) -> Option<ShellAction> {
        let app = self.launcher_match(index)?.clone();
        self.close_launcher_menu();
        Some(ShellAction::LaunchApp(app))
    }

    /// Highlights the `next` match: redraws the two rows that changed, or
    /// the list when it scrolls.
    fn select_match(&mut self, next: usize) {
        let Some(layout) = self.launcher_menu_layout() else {
            return;
        };
        let Some(menu) = &mut self.launcher_menu else {
            return;
        };
        if menu.selected == next {
            return;
        }
        let old = std::mem::replace(&mut menu.selected, next);
        let first = menu.first;
        self.keep_selection_listed();
        if self.launcher_menu.as_ref().map(|menu| menu.first) == Some(first) {
            for index in [old, next] {
                if let Some(row) = layout.row(index) {
                    self.damage.add(row);
                }
            }
        } else {
            self.damage.add(layout.list);
        }
    }

    /// A key pressed while the Start menu is open: it moves the highlight,
    /// starts the highlighted app, closes the menu or edits the search.
    fn menu_key(&mut self, code: &str, keysym: u32) -> Option<ShellAction> {
        let (matches, selected) = self
            .launcher_menu
            .as_ref()
            .map_or((0, 0), |menu| (menu.matches.len(), menu.selected));
        let backwards = code == "ArrowUp" || (code == "Tab" && self.modifiers.shift.held());
        match code {
            "Escape" => self.close_launcher_menu(),
            "Enter" | "NumpadEnter" => return self.launch_match(selected),
            "ArrowUp" | "ArrowDown" | "Tab" if matches > 0 => {
                let next = if backwards {
                    selected.checked_sub(1).unwrap_or(matches - 1)
                } else {
                    (selected + 1) % matches
                };
                self.select_match(next);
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

    /// Changes the Start menu's search, which highlights its first match,
    /// when `edit` says it changed. The search box and the list are
    /// redrawn; the whole card and its shadow only when its size changed.
    fn edit_query(&mut self, edit: impl FnOnce(&mut String) -> bool) {
        let Some(before) = self.launcher_menu_layout() else {
            return;
        };
        let Some(menu) = &mut self.launcher_menu else {
            return;
        };
        if !edit(&mut menu.query) {
            return;
        }
        menu.selected = 0;
        menu.first = 0;
        menu.hovered = None;
        self.find_matches();
        let Some(after) = self.launcher_menu_layout() else {
            return;
        };
        if before.card == after.card {
            self.damage.add(after.search);
            self.damage.add(after.list);
        } else {
            self.damage_card(before.card);
            self.damage_card(after.card);
        }
    }

    fn click_pill(&mut self, id: WindowId) {
        let minimized = self.window(id).is_some_and(|window| window.minimized);
        if !minimized && self.focused() == Some(id) {
            self.minimize(id);
        } else {
            self.raise(id);
        }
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
        };
        self.set_snap_preview(preview);
    }

    fn drag_resize(&mut self, id: WindowId, edges: Edges, from: Rect, delta: (i32, i32)) {
        let Some(index) = self.index(id) else {
            return;
        };
        let (mut left, mut top, mut right, mut bottom) =
            (from.x(), from.y(), from.right(), from.bottom());
        match edges.horizontal {
            Some(Horizontal::Left) => left = (left + delta.0).min(right - MIN_WIDTH),
            Some(Horizontal::Right) => right = (right + delta.0).max(left + MIN_WIDTH),
            None => {}
        }
        let work = self.work_area();
        match edges.vertical {
            Some(Vertical::Top) => top = between(top + delta.1, work.y(), bottom - MIN_HEIGHT),
            Some(Vertical::Bottom) => bottom = (bottom + delta.1).max(top + MIN_HEIGHT),
            None => {}
        }
        let rect = Rect::new_clamped(left, top, right - left, bottom - top);
        self.set_rect(index, rect, Placement::Normal);
    }

    /// Ends a drag of `id`, which is going away from under the pointer.
    fn cancel_drag_of(&mut self, id: WindowId) {
        if self.drag.is_some_and(|drag| drag.window() == id) {
            self.drag = None;
            self.set_snap_preview(None);
        }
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
            for rect in [self.snap_preview, preview].into_iter().flatten() {
                self.damage.add(rect);
            }
            self.snap_preview = preview;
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
        let Some(current) = self.window(id).map(|window| window.placement) else {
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

    /// Moves a window to `placement`, remembering its floating frame.
    fn place(&mut self, id: WindowId, placement: Placement) {
        let Some(index) = self.index(id) else {
            return;
        };
        let window = &mut self.windows[index];
        if window.placement == Placement::Normal {
            window.normal = window.rect;
        }
        let rect = self.placement_rect(placement, self.windows[index].normal);
        self.set_rect(index, rect, placement);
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
            Placement::SnappedLeft => Rect::new_clamped(work.x(), work.y(), half, work.height()),
            Placement::SnappedRight => Rect::new_clamped(
                work.x() + half,
                work.y(),
                work.width() - half,
                work.height(),
            ),
        }
    }

    /// Sets a window's frame and placement, damaging both frames.
    fn set_rect(&mut self, index: usize, rect: Rect, placement: Placement) {
        let window = &mut self.windows[index];
        let old = window.rect;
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

    fn minimize(&mut self, id: WindowId) {
        let Some(index) = self.index(id) else {
            return;
        };
        self.cancel_drag_of(id);
        if matches!(self.hover, Some(Hover::Button(hovered, _)) if hovered == id) {
            self.clear_hover();
        }
        let mut window = self.windows.remove(index);
        window.minimized = true;
        let rect = window.rect;
        // Minimized windows go to the back, so `Alt+Tab` lists them last.
        self.windows.insert(0, window);
        self.damage_frame(rect);
        self.damage_focus_and_taskbar();
    }

    /// Restores, focuses and raises a window.
    fn raise(&mut self, id: WindowId) {
        let Some(index) = self.index(id) else {
            return;
        };
        let was_focused = self.focused();
        if was_focused == Some(id) && index + 1 == self.windows.len() {
            return;
        }
        let mut window = self.windows.remove(index);
        window.minimized = false;
        let rect = window.rect;
        self.windows.push(window);
        self.damage_frame(rect);
        if let Some(previous) = was_focused.and_then(|previous| self.window(previous)) {
            let previous = previous.rect;
            self.damage_frame(previous);
        }
        self.damage_focus_and_taskbar();
    }

    fn cycle_switcher(&mut self) {
        let backwards = self.modifiers.shift.held();
        let step = |selected: usize, count: usize| {
            if backwards {
                (selected + count - 1) % count
            } else {
                (selected + 1) % count
            }
        };
        if let Some(switcher) = &mut self.switcher {
            switcher.selected = step(switcher.selected, switcher.order.len().max(1));
        } else {
            let order: Vec<WindowId> = self.windows.iter().rev().map(|window| window.id).collect();
            if order.is_empty() {
                return;
            }
            // Opening already takes the first step away from the focused
            // window.
            let selected = step(0, order.len());
            self.switcher = Some(Switcher { order, selected });
        }
        self.damage_switcher();
    }

    /// Refits windows to the screen, chrome and taskbar after a change,
    /// damaging the old and new frames of each window that moved.
    fn relayout(&mut self) {
        let work = self.work_area();
        let borderless = self.is_borderless();
        for index in 0..self.windows.len() {
            let window = &self.windows[index];
            let rect = match window.placement {
                Placement::Normal if !borderless => {
                    let normal = window.normal;
                    let width = normal
                        .width()
                        .min(work.width())
                        .max(MIN_WIDTH.min(work.width()));
                    let height = normal
                        .height()
                        .min(work.height())
                        .max(MIN_HEIGHT.min(work.height()));
                    Rect::new_clamped(
                        between(
                            normal.x(),
                            work.x() - width + KEEP_VISIBLE,
                            work.right() - KEEP_VISIBLE,
                        ),
                        between(normal.y(), work.y(), work.bottom() - TITLEBAR_HEIGHT),
                        width,
                        height,
                    )
                }
                placement => self.placement_rect(placement, window.normal),
            };
            let window = &mut self.windows[index];
            let old = std::mem::replace(&mut window.rect, rect);
            if window.placement == Placement::Normal && !borderless {
                window.normal = rect;
            }
            if old != rect && !window.minimized {
                self.damage_frame(old);
                self.damage_frame(rect);
            }
        }
    }

    fn index(&self, id: WindowId) -> Option<usize> {
        self.windows.iter().position(|window| window.id == id)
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
            self.damage.add(card.outset(SHADOW_EXTENT));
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

/// How wide a taskbar pill wants to be for `title`: its padding, app tile
/// and title, within [`PILL_MIN_WIDTH`] and [`PILL_MAX_WIDTH`].
fn pill_width(title: &str) -> i32 {
    let chars = i32::try_from(title.chars().count()).unwrap_or(i32::MAX);
    (2 * PILL_PADDING + PILL_ICON + PILL_ICON_GAP)
        .saturating_add(chars.saturating_mul(PILL_CHAR_WIDTH))
        .clamp(PILL_MIN_WIDTH, PILL_MAX_WIDTH)
}

/// Which edges of `rect` the point grabs, if any: the outer few pixels of
/// each side, and a longer stretch near each corner.
fn resize_edges(rect: Rect, x: i32, y: i32) -> Option<Edges> {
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
    Some(Edges {
        horizontal,
        vertical,
    })
}

#[cfg(test)]
mod tests {
    use hotseat_proto::{ColorScheme, ThemeConfig, ThemePalette};

    use super::*;

    const WIDTH: u16 = 1280;
    const HEIGHT: u16 = 800;

    struct Desk {
        wm: WindowManager,
        now: Instant,
    }

    impl Desk {
        fn new(theme: Theme) -> Self {
            Self {
                wm: WindowManager::new(WIDTH, HEIGHT, theme, SeatMode::Agent),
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
        assert_eq!(close.x(), rect.x() + BUTTON_MARGIN);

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
        }
    }

    /// A desk offering a browser and three apps, in the menu's order.
    fn desk_with_apps(theme: Theme) -> Desk {
        let mut desk = Desk::new(theme);
        desk.wm.set_apps(vec![
            entry("chromium", "Chromium", Some("Browse the web"), true),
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

        /// The middle of the menu's `index`th listed app.
        fn row(&self, index: usize) -> (i32, i32) {
            let (_, row) = self.menu().rows().nth(index).expect("listed");
            (row.x() + row.width() / 2, row.y() + row.height() / 2)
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

    #[test]
    fn the_launcher_toggles_the_menu_just_above_the_taskbar() {
        let mut desk = desk_with_apps(Theme::default());
        assert!(desk.wm.launcher_menu_layout().is_none());
        desk.wm.take_damage();
        desk.open_menu();
        let menu = desk.menu();
        let bar = desk.wm.taskbar_layout().expect("taskbar").bar;
        assert_eq!(menu.card.x(), (i32::from(WIDTH) - menu.card.width()) / 2);
        assert_eq!(menu.card.bottom(), bar.y() - MENU_MARGIN);
        assert_eq!(menu.rows().count(), 4);
        assert!(menu.card.contains(menu.search.x(), menu.search.y()));
        let damage = desk.wm.take_damage();
        assert!(
            damage
                .iter()
                .any(|rect| rect.contains(menu.card.x(), menu.card.y())),
            "the menu is drawn"
        );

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
        let (x, y) = desk.row(2);
        // Hovering highlights it without moving the keyboard's choice.
        desk.move_to(x, y);
        let menu = desk.wm.launcher_menu().expect("open");
        assert_eq!((menu.hovered, menu.selected), (Some(2), 0));
        let pressed = desk.down(x, y);
        assert!(launched("Text Editor")(&pressed), "{pressed:?}");
        assert_eq!(desk.up(x, y), None);
        assert!(desk.wm.launcher_menu().is_none());
    }

    #[test]
    fn typing_filters_the_apps_and_backspace_brings_them_back() {
        let mut desk = desk_with_apps(Theme::default());
        let window = desk.wm.add_window("Doc");
        desk.open_menu();
        // By name or description, ignoring case, keysyms or not.
        desk.type_keysyms("TE");
        assert_eq!(desk.matches(), ["Text Editor"]);
        assert_eq!(desk.tap("Backspace"), None);
        assert_eq!(desk.wm.launcher_menu().expect("open").query, "T");
        assert_eq!(desk.tap("Backspace"), None);
        assert_eq!(desk.matches().len(), 4);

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
            desk.menu().rows().next().is_none(),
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
    fn arrows_pick_an_app_and_enter_starts_it() {
        let mut desk = desk_with_apps(Theme::default());
        desk.open_menu();
        assert_eq!(desk.tap("ArrowDown"), None);
        assert_eq!(desk.tap("ArrowDown"), None);
        assert_eq!(desk.tap("ArrowUp"), None);
        assert_eq!(desk.wm.launcher_menu().expect("open").selected, 1);
        // Around the ends.
        desk.tap("ArrowUp");
        desk.tap("ArrowUp");
        assert_eq!(desk.wm.launcher_menu().expect("open").selected, 3);
        desk.tap("Tab");
        assert_eq!(desk.wm.launcher_menu().expect("open").selected, 0);
        desk.tap("Tab");
        let started = desk.tap("Enter");
        assert!(launched("Calculator")(&started), "{started:?}");
        assert!(desk.wm.launcher_menu().is_none());
    }

    #[test]
    fn a_long_list_scrolls_to_keep_the_choice_in_view() {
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
        desk.open_menu();
        assert_eq!(desk.menu().rows().count(), MENU_MAX_ROWS);
        for _ in 0..10 {
            desk.tap("ArrowDown");
        }
        let rows: Vec<(usize, Rect)> = desk.menu().rows().collect();
        assert_eq!(rows.last().map(|&(index, _)| index), Some(10));
        assert_eq!(rows.first().map(|&(index, _)| index), Some(3));
        let (x, y) = desk.row(MENU_MAX_ROWS - 1);
        assert!(launched("App 10")(&desk.down(x, y)));

        // On a short screen it lists only what fits.
        let mut short = Desk::new(Theme::default());
        short.wm.resize_viewport(400, 260);
        short.wm.set_apps(vec![entry("a", "A", None, false); 6]);
        short.open_menu();
        let menu = short.menu();
        assert!(menu.rows().count() < 6, "{}", menu.rows().count());
        assert!(menu.card.y() >= 0);
    }

    /// A desk offering twenty apps, all matching `a`, so the menu stays as
    /// tall while a search for it is typed.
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
    fn hovering_from_row_to_row_redraws_only_those_rows() {
        let mut desk = desk_with_apps(Theme::default());
        desk.open_menu();
        let (x, y) = desk.row(1);
        desk.move_to(x, y);
        desk.wm.take_damage();

        let (x, y) = desk.row(2);
        desk.move_to(x, y);
        let menu = desk.menu();
        let rows = menu
            .row(1)
            .expect("listed")
            .union(menu.row(2).expect("listed"));
        let damage = desk.wm.take_damage();
        assert_ne!(damage, [], "the rows are redrawn");
        assert!(all_within(&damage, rows), "{damage:?} beyond {rows:?}");
        let launcher = desk.wm.taskbar_layout().expect("taskbar").launcher;
        assert!(
            damage
                .iter()
                .all(|rect| rect.intersect(launcher).is_none()
                    && rect.intersect(menu.search).is_none()),
            "{damage:?}"
        );

        // The same row again, or off the rows on the card: nothing, then
        // only the row left.
        desk.move_to(x + 1, y);
        assert_eq!(desk.wm.take_damage(), []);
        desk.move_to(menu.search.x() + 2, menu.search.y() + 2);
        assert!(all_within(
            &desk.wm.take_damage(),
            menu.row(2).expect("listed")
        ));
    }

    #[test]
    fn arrows_redraw_the_two_rows_and_scroll_redraws_the_list() {
        let mut desk = desk_with_many_apps();
        desk.open_menu();
        desk.wm.take_damage();
        desk.tap("ArrowDown");
        let menu = desk.menu();
        let rows = menu
            .row(0)
            .expect("listed")
            .union(menu.row(1).expect("listed"));
        let damage = desk.wm.take_damage();
        assert_ne!(damage, [], "something is redrawn");
        assert!(all_within(&damage, rows), "{damage:?}");

        // Past the last row listed, the list scrolls and only it redraws.
        for _ in 1..MENU_MAX_ROWS {
            desk.tap("ArrowDown");
        }
        let damage = desk.wm.take_damage();
        assert!(all_within(&damage, menu.list), "{damage:?}");
    }

    #[test]
    fn typing_redraws_the_search_and_list_unless_the_card_resizes() {
        let mut desk = desk_with_many_apps();
        desk.open_menu();
        desk.wm.take_damage();
        let menu = desk.menu();
        desk.type_keysyms("a");
        let damage = desk.wm.take_damage();
        assert_ne!(damage, [], "something is redrawn");
        assert!(
            all_within(&damage, menu.search.union(menu.list)),
            "{damage:?}"
        );

        // A search that lists fewer apps shrinks the card: it and its
        // shadow redraw, where it was and is.
        desk.type_keysyms("pp 05");
        let damage = desk.wm.take_damage();
        let (width, height) = desk.wm.size();
        let outset = menu
            .card
            .outset(SHADOW_EXTENT)
            .intersect(Rect::new_clamped(0, 0, width, height))
            .expect("on the screen");
        assert!(
            damage
                .iter()
                .any(|rect| rect.intersect(outset) == Some(outset)),
            "{damage:?}"
        );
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
        for code in ["ArrowDown", "ArrowUp", "Tab"] {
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
        assert_eq!(desk.rect(id).y(), TASKBAR_HEIGHT);
        assert_eq!(desk.wm.taskbar_layout().expect("taskbar").bar.y(), 0);

        desk.wm.resize_viewport(800, 600);
        assert_eq!(
            desk.rect(id),
            Rect::new_clamped(0, TASKBAR_HEIGHT, 800, 600 - TASKBAR_HEIGHT)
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
        desk.wm.set_clock("");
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
        let dot = desk.wm.taskbar_layout().and_then(|layout| layout.mode_dot);
        assert_eq!(desk.wm.take_damage(), dot.into_iter().collect::<Vec<_>>());
    }

    #[test]
    fn titles_and_the_clock_are_cut_to_a_label() {
        let mut desk = Desk::new(Theme::default());
        let id = desk.wm.add_window("x".repeat(10_000));
        assert_eq!(desk.wm.window(id).expect("window").title().len(), 256);
        desk.wm.set_title(id, "\u{e9}".repeat(10_000));
        assert_eq!(desk.wm.window(id).expect("window").title().len(), 256);
        desk.wm.set_clock("9".repeat(10_000));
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
        let (over_b, over_a, desktop) = ((560, 400), (60, 300), (1200, 100));
        assert_eq!(
            desk.move_to(over_a.0, over_a.1),
            Some(desk.to_app(a, 60, 300))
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
            Some(desk.to_app(b, 560, 400))
        );
        assert_eq!(
            desk.press(over_a.0, over_a.1, MouseButton::Right),
            Some(desk.to_app(b, 60, 300))
        );
        assert_eq!(desk.wm.focused(), Some(b));
        assert_eq!(
            desk.release(over_a.0, over_a.1, MouseButton::Right),
            Some(desk.to_app(b, 60, 300))
        );
        assert_eq!(
            desk.move_to(desktop.0, desktop.1),
            Some(desk.to_app(b, 1200, 100))
        );
        assert_eq!(
            desk.up(desktop.0, desktop.1),
            Some(desk.to_app(b, 1200, 100))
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
            Some(desk.to_app(b, 560, 400))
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
}
