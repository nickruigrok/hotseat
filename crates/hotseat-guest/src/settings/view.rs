//! Settings' window: a sidebar of sections on the window's glass, and the
//! chosen section's cards on a content sheet that scrolls, drawn in the
//! desktop's own theme.

use std::mem::{Discriminant, discriminant};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use hotseat_proto::{
    ColorScheme, HexColor, TaskbarPosition, Theme, ThemeConfig, ThemePalette, Wallpaper,
    WallpaperPreset, WindowControlsPosition,
};
use tiny_skia::{ColorU8, Pixmap, Transform};

use crate::damage::Rect;
use crate::files_app::DOCUMENTS;
use crate::shell::{Palette, ShellStyle, to_f32};
use crate::shell_ipc::{ShellClient, ShellInfo, ShellRequest, personalize, theme_config};
use crate::ui::draw::{self, BODY, CAPTION, CAPTION_STRONG, HERO, LabelCache};
use crate::ui::icons::Glyph;
use crate::ui::motion::{ColorFade, FAST, SmoothScroll, Tween};
use crate::ui::tokens::{
    CARD_INSET, CONTROL_HEIGHT, CONTROL_RADIUS, PAGE_PADDING, ROW_HEIGHT, TALL_ROW_HEIGHT,
};
use crate::ui::widgets::{PAGE_TITLE_GAP, TOGGLE_SIZE, Ui};
use crate::ui::window::{AppView, PointerEvent};
use crate::ui::{pane, wallpaper};
use crate::wayland::keys::{KEY_DOWN, KEY_ENTER, KEY_ESC, KEY_SPACE, KEY_TAB, KEY_UP, SHIFT};

/// The gap between wallpaper tiles, and between a tile and its name.
const TILE_GAP: i32 = 16;
const TILE_NAME_GAP: i32 = 8;
/// An accent swatch's radius, the gap between swatches, and the room their
/// selection ring takes around them.
const SWATCH_RADIUS: i32 = 10;
const SWATCH_GAP: i32 = 12;
const SWATCH_RING: i32 = 4;
/// How much taller the accent row grows with its swatches on a line of
/// their own.
const SWATCH_LINE: i32 = 2 * (SWATCH_RADIUS + SWATCH_RING) + 8;
/// A row's leading icon box, and the gap after it.
const ROW_ICON: i32 = 28;
const ROW_ICON_GAP: i32 = 12;
/// About's header card: its title and subtitle lines, 4 pixels apart,
/// inside the card's 16 pixel padding.
const HERO_LINE: i32 = 22;
const CAPTION_LINE: i32 = 16;
const HEADER_HEIGHT: i32 = 2 * CARD_INSET + HERO_LINE + 4 + CAPTION_LINE;
/// How long a new accent eases in.
const ACCENT_FADE: Duration = Duration::from_millis(180);
/// The badge on the custom image's row while it is the wallpaper, and the
/// gap between it and the row's button.
const IN_USE: &str = "In use";
const IN_USE_GAP: i32 = 10;
/// The focus ring's width, and how far out of its control it draws.
const FOCUS_RING: i32 = 2;

/// The accent colors offered: blue, indigo, violet, emerald, amber, rose
/// and slate.
const ACCENTS: [u32; 7] = [
    0x25_63EB, 0x4F_46E5, 0x7C_3AED, 0x05_9669, 0xD9_7706, 0xE1_1D48, 0x47_5569,
];

/// The taskbar's positions, in its segmented control's order.
const TASKBAR_POSITIONS: [TaskbarPosition; 3] = [
    TaskbarPosition::Bottom,
    TaskbarPosition::Top,
    TaskbarPosition::Hidden,
];

/// A part of Settings, in the sidebar's order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    /// Light or dark, wallpaper and accent.
    Appearance,
    /// Taskbar and windows.
    Desktop,
    /// The Seat itself.
    About,
}

impl Section {
    const ALL: [Self; 3] = [Self::Appearance, Self::Desktop, Self::About];

    const fn title(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::Desktop => "Desktop",
            Self::About => "About",
        }
    }

    const fn glyph(self) -> Glyph {
        match self {
            Self::Appearance => Glyph::Appearance,
            Self::Desktop => Glyph::Desktop,
            Self::About => Glyph::About,
        }
    }
}

/// What a click does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Section(Section),
    Mode(ColorScheme),
    Wallpaper(WallpaperPreset),
    TogglePicker,
    Image(usize),
    Accent(usize),
    ReducedMotion,
    Taskbar(TaskbarPosition),
    Controls(WindowControlsPosition),
    Clock,
}

/// Settings' state and drawing.
#[derive(Debug)]
pub struct SettingsView {
    info: ShellInfo,
    style: ShellStyle,
    section: Section,
    /// PNG and WebP images in Documents a person can pick, listed
    /// each time the picker opens.
    images: Vec<PathBuf>,
    /// The image last picked, while it is the wallpaper.
    picked: Option<PathBuf>,
    picker_open: bool,
    user: String,
    client: Option<ShellClient>,
    /// Why the last change failed.
    notice: Option<&'static str>,
    pointer: Option<(i32, i32)>,
    /// The control the keyboard moved to, until the pointer presses.
    focus: Option<Action>,
    /// The control the button went down on, which acts if it is let go
    /// there.
    pressed: Option<Action>,
    hits: Vec<(Rect, Action)>,
    scroll: SmoothScroll,
    /// The pane's content height and the window's, from the last frame.
    content_height: i32,
    height: i32,
    /// The presets drawn small, for a scheme and size.
    thumbnails: Option<(ColorScheme, (u32, u32), Vec<Pixmap>)>,
    /// The toggle or segmented control last changed, by its kind of
    /// action, and its knob or thumb sliding to the new position.
    slide: Option<(Discriminant<Action>, Tween)>,
    /// The accent drawn, easing to each new one.
    accent: ColorFade,
    /// When the frame being drawn is drawn.
    now: Instant,
}

impl SettingsView {
    /// Settings for a desktop described by `info`, run by `user`. Without
    /// a client, changes apply to the view alone.
    #[must_use]
    pub fn new(info: ShellInfo, user: String) -> Self {
        let style = ShellStyle::resolve(&info.theme);
        Self {
            accent: ColorFade::settled(style.palette.accent),
            style,
            info,
            section: Section::Appearance,
            images: Vec::new(),
            picked: None,
            picker_open: false,
            user,
            client: None,
            notice: None,
            pointer: None,
            focus: None,
            pressed: None,
            hits: Vec::new(),
            scroll: SmoothScroll::default(),
            content_height: 0,
            height: 0,
            thumbnails: None,
            slide: None,
            now: Instant::now(),
        }
    }

    /// Applies changes to the desktop through `client`.
    #[must_use]
    pub fn with_client(mut self, client: ShellClient) -> Self {
        self.client = Some(client);
        self
    }

    /// Shows `section`, as the desktop is now.
    pub fn show(&mut self, section: Section) {
        self.section = section;
        self.scroll.jump_to(0.0);
        self.focus = None;
        self.pressed = None;
        self.refresh();
    }

    /// Reads the desktop's state again, for what changed while Settings
    /// sat open: the host's theme, the screen. Returns whether it changed;
    /// when the desktop can't answer, what is shown stays, notice and all.
    fn refresh(&mut self) -> bool {
        let Some(client) = &mut self.client else {
            return false;
        };
        let info = match client.request(&ShellRequest::GetInfo) {
            Ok(info) => info,
            Err(error) => {
                tracing::debug!(%error, "the desktop's state couldn't be read again");
                return false;
            }
        };
        let changed = info != self.info || self.notice.is_some();
        self.style = ShellStyle::resolve(&info.theme);
        if self.style.reduced_motion {
            self.finish_animations();
        }
        self.info = info;
        self.apply_lock_state();
        self.notice = None;
        changed
    }

    /// Clears transient UI state that became invalid after a lock update.
    fn apply_lock_state(&mut self) {
        if self.info.locked.wallpaper {
            self.picker_open = false;
        }
        if self.focus.is_some_and(|action| self.is_locked(action)) {
            self.focus = None;
        }
        if self.pressed.is_some_and(|action| self.is_locked(action)) {
            self.pressed = None;
        }
    }

    /// Whether the host locked the setting `action` would change.
    const fn is_locked(&self, action: Action) -> bool {
        let locked = self.info.locked;
        match action {
            Action::Section(_) => false,
            Action::Mode(_) => locked.mode,
            Action::Wallpaper(_) | Action::TogglePicker | Action::Image(_) => locked.wallpaper,
            Action::Accent(_) => locked.accent,
            Action::ReducedMotion => locked.reduced_motion,
            Action::Taskbar(_) => locked.taskbar,
            Action::Controls(_) => locked.window_controls,
            Action::Clock => locked.clock,
        }
    }

    fn act(&mut self, action: Action) {
        if self.is_locked(action) {
            return;
        }
        let from = self.position(action);
        // Only what the click changes goes to the desktop, so what the
        // person never touched stays the host's to decide.
        let mut config = ThemeConfig::default();
        match action {
            Action::Section(section) => return self.show(section),
            Action::TogglePicker => return self.toggle_picker(),
            Action::Mode(scheme) => config.mode = Some(scheme),
            Action::Wallpaper(preset) => {
                set_palettes(&mut config, |palette| {
                    palette.wallpaper = Some(Wallpaper::Preset(preset));
                });
            }
            Action::Image(index) => {
                let Some(image) = self
                    .images
                    .get(index)
                    .and_then(|path| super::read_wallpaper(path))
                else {
                    self.notice = Some(
                        "That image can't be used: pick a PNG or WebP image of at most 512 KiB and 4096×4096 pixels.",
                    );
                    return;
                };
                set_palettes(&mut config, |palette| {
                    palette.wallpaper = Some(image.clone());
                });
            }
            Action::Accent(index) => {
                let Some(accent) = ACCENTS
                    .get(index)
                    .and_then(|rgb| format!("#{rgb:06X}").parse::<HexColor>().ok())
                else {
                    return;
                };
                set_palettes(&mut config, |palette| palette.accent = Some(accent.clone()));
                config.accent = Some(accent);
            }
            Action::ReducedMotion => {
                self.refresh();
                if self.is_locked(action) {
                    return;
                }
                config.reduced_motion = Some(!self.style.reduced_motion);
            }
            Action::Taskbar(position) => config.taskbar = Some(position),
            Action::Controls(position) => config.window_controls = Some(position),
            Action::Clock => {
                self.refresh();
                if self.is_locked(action) {
                    return;
                }
                config.clock = Some(!self.style.clock);
            }
        }
        let picked = match action {
            Action::Image(index) => self.images.get(index).cloned(),
            Action::Wallpaper(_) => None,
            _ => self.picked.clone(),
        };
        self.set_theme(Theme::Config(Box::new(config)));
        if self.notice.is_none() {
            self.picked = picked;
            if self.style.reduced_motion {
                self.slide = None;
            } else if let (Some(from), Some(to)) = (from, self.position(action)) {
                let mut slide = Tween::settled(from);
                slide.retarget(to, Instant::now(), FAST);
                self.slide = Some((discriminant(&action), slide));
            }
        }
    }

    /// Where the toggle or segmented control `action` belongs to stands:
    /// 0 or 1 for a toggle, the chosen option's index for the other.
    fn position(&self, action: Action) -> Option<f32> {
        let style = &self.style;
        let index = match action {
            Action::Mode(_) => usize::from(style.scheme == ColorScheme::Dark),
            Action::Taskbar(_) => TASKBAR_POSITIONS
                .iter()
                .position(|&position| position == style.taskbar)
                .unwrap_or(0),
            Action::Controls(_) => {
                usize::from(style.window_controls == WindowControlsPosition::Left)
            }
            Action::Clock => usize::from(style.clock),
            Action::ReducedMotion => usize::from(style.reduced_motion),
            _ => return None,
        };
        Some(to_f32(i32::try_from(index).unwrap_or(0)))
    }

    /// Where `action`'s toggle or segmented control is drawn: where it
    /// stands, or on its way there after a change.
    fn drawn_position(&self, action: Action) -> f32 {
        let target = self.position(action).unwrap_or(0.0);
        match self.slide {
            Some((kind, slide)) if kind == discriminant(&action) => slide.toward(target, self.now),
            _ => target,
        }
    }

    /// The Documents folder, whose images the picker offers.
    fn documents(&self) -> PathBuf {
        self.info.files_dir.join(DOCUMENTS)
    }

    /// Opens the image picker on Documents as it is now, or closes
    /// it, keeping the page scrolled within what is left of it.
    fn toggle_picker(&mut self) {
        let open = self.picker_height();
        self.picker_open = !self.picker_open;
        if self.picker_open {
            self.images = super::wallpaper_images(&self.documents());
        } else {
            self.content_height -= open - self.picker_height();
            self.clamp_scroll();
        }
    }

    /// The picker's part of the wallpaper card: its row, and its list
    /// while open.
    fn picker_height(&self) -> i32 {
        if self.picker_open {
            let listed = i32::try_from(self.images.len().max(1)).unwrap_or(i32::MAX);
            TALL_ROW_HEIGHT
                .saturating_add(listed.saturating_mul(36))
                .saturating_add(8)
        } else {
            TALL_ROW_HEIGHT
        }
    }

    /// Sends the person's `choice` to the desktop, which keeps the rest of
    /// its theme.
    fn set_theme(&mut self, choice: Theme) {
        self.notice = None;
        match &mut self.client {
            Some(client) => match client.request(&ShellRequest::SetTheme { theme: choice }) {
                Ok(info) => self.info = info,
                Err(error) => {
                    tracing::warn!(%error, "the desktop refused the theme");
                    self.notice = Some("The desktop didn't take that change. Try again.");
                }
            },
            None => self.info.theme = personalize(self.info.theme.clone(), Some(&choice)),
        }
        self.style = ShellStyle::resolve(&self.info.theme);
        if self.style.reduced_motion {
            self.finish_animations();
        }
        self.apply_lock_state();
    }

    /// The click target under the pointer.
    fn hovered(&self) -> Option<Action> {
        let (x, y) = self.pointer?;
        self.hits
            .iter()
            .rev()
            .find(|(rect, _)| rect.contains(x, y))
            .map(|&(_, action)| action)
    }

    /// Moves the keyboard focus to the next control shown, or the one
    /// before it `backwards`, round from the last to the first.
    fn move_focus(&mut self, backwards: bool) -> bool {
        let controls: Vec<Action> = self
            .hits
            .iter()
            .map(|&(_, action)| action)
            .filter(|action| !matches!(action, Action::Section(_)))
            .collect();
        let count = controls.len();
        let at = self
            .focus
            .and_then(|focus| controls.iter().position(|&action| action == focus));
        let next = match at {
            Some(at) if backwards => at + count - 1,
            Some(at) => at + 1,
            None if backwards => count.saturating_sub(1),
            None => 0,
        };
        let focus = controls.get(next % count.max(1)).copied();
        let changed = focus != self.focus;
        self.focus = focus;
        changed
    }

    /// How far the page scrolls.
    fn max_scroll(&self) -> f32 {
        to_f32((self.content_height - self.height).max(0))
    }

    /// Moves the page `delta` pixels further, within its length, gliding
    /// when `smooth`; returns whether that moved it.
    fn scroll_by(&mut self, delta: f32, smooth: bool) -> bool {
        let target = (self.scroll.target() + delta).clamp(0.0, self.max_scroll());
        self.scroll
            .scroll(target, Instant::now(), smooth && !self.style.reduced_motion)
    }

    /// Keeps the page within its length, at once.
    fn clamp_scroll(&mut self) {
        self.scroll.clamp(self.max_scroll());
    }

    /// The offered accent in use: the one the theme sets for the current
    /// scheme, or Blue, whose shade each scheme picks, when it sets none.
    fn accent_index(&self) -> Option<usize> {
        let config = theme_config(&self.info.theme);
        let palette = match self.style.scheme {
            ColorScheme::Light => config.light.as_ref(),
            ColorScheme::Dark => config.dark.as_ref(),
        };
        let Some(accent) = palette
            .and_then(|palette| palette.accent.as_ref())
            .or(config.accent.as_ref())
        else {
            return Some(0);
        };
        ACCENTS
            .iter()
            .position(|rgb| accent.as_str().eq_ignore_ascii_case(&format!("#{rgb:06X}")))
    }

    /// The colors to draw with at `now`: the theme's, its accent easing in
    /// from the one drawn before when it changed.
    fn palette(&mut self, now: Instant) -> Palette {
        if self.style.reduced_motion {
            self.accent = ColorFade::settled(self.style.palette.accent);
            return self.style.palette;
        }
        self.accent
            .retarget(self.style.palette.accent, now, ACCENT_FADE);
        self.style.palette.with_accent(self.accent.value(now))
    }

    /// The presets drawn `size` big for the current scheme.
    fn thumbnails(&mut self, size: (u32, u32)) -> &[Pixmap] {
        let scheme = self.style.scheme;
        let stale = self
            .thumbnails
            .as_ref()
            .is_none_or(|(cached, cached_size, _)| (*cached, *cached_size) != (scheme, size));
        if stale {
            let drawn = WallpaperPreset::ALL
                .iter()
                .filter_map(|&preset| {
                    wallpaper::render(&Wallpaper::Preset(preset), size.0, size.1, scheme)
                })
                .collect();
            self.thumbnails = Some((scheme, size, drawn));
        }
        self.thumbnails
            .as_ref()
            .map_or(&[], |(_, _, drawn)| drawn.as_slice())
    }
}

/// Runs `change` on both schemes' palettes, so a choice holds in light and
/// dark.
fn set_palettes(config: &mut ThemeConfig, change: impl Fn(&mut ThemePalette)) {
    change(config.light.get_or_insert_with(ThemePalette::default));
    change(config.dark.get_or_insert_with(ThemePalette::default));
}

fn accent_color(rgb: u32) -> ColorU8 {
    let [_, r, g, b] = rgb.to_be_bytes();
    draw::rgb(r, g, b)
}

impl AppView for SettingsView {
    fn title(&self) -> &'static str {
        "Settings"
    }

    fn app_id(&self) -> &'static str {
        "hotseat-settings"
    }

    fn font(&self) -> Option<&str> {
        self.style.font.as_deref()
    }

    fn render(&mut self, pixmap: &mut Pixmap, labels: &mut LabelCache, width: u32, height: u32) {
        let (width, height) = (
            i32::try_from(width).unwrap_or(i32::MAX),
            i32::try_from(height).unwrap_or(i32::MAX),
        );
        self.height = height;
        self.now = Instant::now();
        let palette = self.palette(self.now);
        self.scroll.advance(self.now);
        self.draw_frame(pixmap, labels, palette, width, height);
        let offset = self.scroll.offset();
        self.clamp_scroll();
        if self.scroll.offset() != offset {
            self.draw_frame(pixmap, labels, palette, width, height);
        }
    }

    fn on_pointer(&mut self, event: PointerEvent) -> bool {
        let before = self.hovered();
        let mut changed = false;
        match event {
            PointerEvent::Motion { x, y } => self.pointer = Some((x, y)),
            // Held, the pointer leaves only once the press is over: a
            // control pressed is let go without acting.
            PointerEvent::Leave => {
                self.pointer = None;
                changed = self.pressed.take().is_some();
            }
            PointerEvent::Press { x, y, .. } => {
                self.pointer = Some((x, y));
                changed = self.focus.take().is_some();
                self.pressed = self.hovered();
                changed |= self.pressed.is_some();
            }
            // A control acts when the button comes up on the one it went
            // down on, so sliding off lets it go.
            PointerEvent::Release { x, y } => {
                self.pointer = Some((x, y));
                if let Some(pressed) = self.pressed.take() {
                    if self.hovered() == Some(pressed) {
                        self.act(pressed);
                    }
                    changed = true;
                }
            }
            PointerEvent::Menu { .. } => {}
        }
        changed || self.hovered() != before
    }

    fn on_scroll(&mut self, _x: i32, _y: i32, (_, delta): (f32, f32), smooth: bool) -> bool {
        if delta == 0.0 {
            return false;
        }
        self.scroll_by(delta, smooth)
    }

    fn on_key(&mut self, key: u32, pressed: bool, modifiers: u32) -> bool {
        let step: isize = match key {
            _ if !pressed => return false,
            // `Escape` lets go of a control held, which then doesn't act.
            KEY_ESC => return self.pressed.take().is_some(),
            KEY_UP => -1,
            KEY_DOWN => 1,
            KEY_TAB => return self.move_focus(modifiers & SHIFT != 0),
            KEY_ENTER | KEY_SPACE => {
                let Some(action) = self.focus else {
                    return false;
                };
                self.act(action);
                return true;
            }
            _ => return false,
        };
        let index = Section::ALL
            .iter()
            .position(|&section| section == self.section)
            .unwrap_or(0);
        match index
            .checked_add_signed(step)
            .and_then(|index| Section::ALL.get(index))
        {
            Some(&section) => {
                self.show(section);
                true
            }
            None => false,
        }
    }

    fn on_resize(&mut self, _width: u32, height: u32) {
        self.height = i32::try_from(height).unwrap_or(i32::MAX);
        self.clamp_scroll();
    }

    fn on_focus(&mut self, focused: bool) -> bool {
        if !focused {
            return self.pressed.take().is_some();
        }
        self.refresh()
    }

    fn on_configure(&mut self) -> bool {
        self.refresh()
    }

    fn cursor(&self) -> &'static str {
        if self.hovered().is_some() {
            "pointer"
        } else {
            "default"
        }
    }

    fn finish_animations(&mut self) {
        self.scroll.jump_to(self.scroll.target());
        self.slide = None;
        self.accent.finish();
    }

    /// Asked of the frame just drawn, so the one a fade settles on is
    /// drawn too.
    fn animating(&self) -> bool {
        self.slide
            .is_some_and(|(_, slide)| slide.is_active(self.now))
            || self.accent.is_active(self.now)
            || self.scroll.is_active()
    }
}

// ---- Drawing ------------------------------------------------------------------

impl SettingsView {
    /// Draws one frame at the current scroll offset, updating `content_height`
    /// and `hits`.
    fn draw_frame(
        &mut self,
        pixmap: &mut Pixmap,
        labels: &mut LabelCache,
        palette: Palette,
        width: i32,
        height: i32,
    ) {
        let scale = labels.scale();
        let pane = pane::begin(pixmap, &palette, ((width, height), scale), true);
        let mut hits = std::mem::take(&mut self.hits);
        hits.clear();
        let window = Rect::new_clamped(0, 0, width, height);
        {
            let mut ui = Ui::new(
                pixmap,
                labels,
                palette,
                (0, 0),
                window,
                self.pointer,
                &mut hits,
            )
            .with_pressed(self.pressed);
            let items = Section::ALL
                .map(|section| (section.glyph(), section.title(), Action::Section(section)));
            let selected = Section::ALL
                .iter()
                .position(|&section| section == self.section)
                .unwrap_or(0);
            let sidebar = pane.sidebar.map_or(0, Rect::width);
            ui.sidebar(sidebar, &items, selected);
        }
        let mut ui = Ui::new(
            pixmap,
            labels,
            palette,
            (0, 0),
            pane.sheet,
            self.pointer,
            &mut hits,
        )
        .with_pressed(self.pressed);
        let column = pane.column;
        let scroll = self.scroll.offset();
        let bottom = self.page(&mut ui, column.x(), column.y() - scroll, column.width());
        self.content_height = bottom + scroll + PAGE_PADDING;
        pane.end(&mut ui, scroll, self.content_height);
        let focused = self
            .focus
            .and_then(|focus| hits.iter().find(|&&(_, action)| action == focus));
        if let Some(&(rect, _)) = focused {
            draw::stroke_rounded(
                pixmap,
                rect.outset(FOCUS_RING),
                [to_f32(CONTROL_RADIUS + FOCUS_RING); 4],
                to_f32(FOCUS_RING),
                palette.accent,
                Transform::from_scale(to_f32(scale), to_f32(scale)),
            );
        }
        self.hits = hits;
    }

    /// Draws the current section from `top`; returns where it ends.
    fn page(&mut self, ui: &mut Ui<'_, Action>, left: i32, top: i32, width: i32) -> i32 {
        let mut y = ui.page_title(self.section.title(), left, top, width);
        if let Some(notice) = self.notice {
            y += PAGE_TITLE_GAP;
            ui.notice(Rect::new_clamped(left, y, width, 34), notice, None);
            y += 34;
        }
        match self.section {
            Section::Appearance => self.appearance(ui, left, y, width),
            Section::Desktop => self.desktop(ui, left, y, width),
            Section::About => self.about(ui, left, y, width),
        }
    }

    fn appearance(&mut self, ui: &mut Ui<'_, Action>, left: i32, y: i32, width: i32) -> i32 {
        let locked = self.info.locked;
        let y = y + PAGE_TITLE_GAP;
        let beside = swatches_beside(width);
        let accent_row = if beside {
            TALL_ROW_HEIGHT
        } else {
            TALL_ROW_HEIGHT + SWATCH_LINE
        };
        ui.card(Rect::new_clamped(
            left,
            y,
            width,
            TALL_ROW_HEIGHT + accent_row,
        ));
        let (options, glyphs) = (["Light", "Dark"], [Glyph::Sun, Glyph::Moon]);
        let size = (ui.segmented_width(&options, &glyphs), CONTROL_HEIGHT);
        let description = Some("Light or dark, across the seat");
        let control = ui.row_or_disabled((left, y), width, "Mode", description, size, !locked.mode);
        let selected = self.drawn_position(Action::Mode(self.style.scheme));
        let mode_action = |index| {
            Action::Mode(if index == 0 {
                ColorScheme::Light
            } else {
                ColorScheme::Dark
            })
        };
        ui.segmented_or_disabled(
            control,
            &options,
            &glyphs,
            selected,
            (!locked.mode).then_some(&mode_action),
        );
        let y = y + TALL_ROW_HEIGHT;
        ui.divider(left + CARD_INSET, y, width - 2 * CARD_INSET);
        let y = accents(
            ui,
            (left, y),
            width,
            beside,
            self.accent_index(),
            !locked.accent,
        );
        let y = ui.section("Wallpaper", left, y, width);
        let y = self.wallpapers(ui, left, y, width, !locked.wallpaper);
        let y = ui.section("Motion", left, y, width);
        ui.card(Rect::new_clamped(left, y, width, TALL_ROW_HEIGHT));
        let control = ui.row_or_disabled(
            (left, y),
            width,
            "Reduce motion",
            Some("Turn off animations across the desktop and apps"),
            TOGGLE_SIZE,
            !locked.reduced_motion,
        );
        let position = self.drawn_position(Action::ReducedMotion);
        ui.toggle_or_disabled(
            (control.x(), control.y()),
            position,
            (!locked.reduced_motion).then_some(Action::ReducedMotion),
        );
        y + TALL_ROW_HEIGHT
    }

    /// The wallpaper card: the presets in one row, then a custom image
    /// and its picker. Returns where it ends.
    fn wallpapers(
        &mut self,
        ui: &mut Ui<'_, Action>,
        left: i32,
        y: i32,
        width: i32,
        enabled: bool,
    ) -> i32 {
        let palette = ui.palette;
        let presets = i32::try_from(WallpaperPreset::ALL.len()).unwrap_or(1);
        let tile_width = (width - 2 * CARD_INSET - TILE_GAP * (presets - 1)) / presets;
        let tile_height = tile_width * 9 / 16;
        // The tiles, their names on a 16 pixel line, and 12 pixels under.
        let tiles = CARD_INSET + tile_height + TILE_NAME_GAP + 16 + 12;
        let picker = if enabled {
            self.picker_height()
        } else {
            TALL_ROW_HEIGHT
        };
        let card = Rect::new_clamped(left, y, width, tiles + picker);
        ui.card(card);
        // Thumbnails in the pixmap's pixels, so they stay sharp.
        let scale = ui.scale();
        let size = (
            u32::try_from((tile_width * scale).max(1)).unwrap_or(1),
            u32::try_from((tile_height * scale).max(1)).unwrap_or(1),
        );
        let thumbnails: Vec<Pixmap> = self.thumbnails(size).to_vec();
        for ((column, preset), thumbnail) in (0..).zip(WallpaperPreset::ALL).zip(&thumbnails) {
            let tile = Rect::new_clamped(
                left + CARD_INSET + column * (tile_width + TILE_GAP),
                y + CARD_INSET,
                tile_width,
                tile_height,
            );
            let chosen = self.style.wallpaper == Wallpaper::Preset(preset);
            wallpaper_tile(ui, tile, preset, thumbnail, chosen, enabled);
        }
        let y = y + tiles;
        ui.divider(left + CARD_INSET, y, width - 2 * CARD_INSET);
        let custom = matches!(self.style.wallpaper, Wallpaper::Image(_));
        let icon = Rect::new_clamped(
            left + CARD_INSET,
            y + (TALL_ROW_HEIGHT - ROW_ICON) / 2,
            ROW_ICON,
            ROW_ICON,
        );
        ui.fill(icon, to_f32(CONTROL_RADIUS), palette.hover);
        let center = (icon.x() + ROW_ICON / 2, icon.y() + ROW_ICON / 2);
        ui.glyph(
            Glyph::Image,
            center,
            if enabled {
                palette.text_muted
            } else {
                draw::with_alpha(palette.text_muted, 120)
            },
        );
        let lead = ROW_ICON + ROW_ICON_GAP;
        let toggle = if enabled && self.picker_open {
            "Hide"
        } else {
            "Choose..."
        };
        // The badge's room is kept out of the title's, so even the
        // narrowest window cuts the title short rather than draw over it.
        let button = ui.button_width(toggle);
        let badge = if custom {
            ui.pill_width(IN_USE) + IN_USE_GAP
        } else {
            0
        };
        let control = ui.row_or_disabled(
            (left + lead, y),
            width - lead,
            "Custom image",
            Some("A PNG or WebP image from your Documents"),
            (badge + button, CONTROL_HEIGHT),
            enabled,
        );
        if custom {
            let center_y = control.y() + CONTROL_HEIGHT / 2;
            let pill_accent = if enabled {
                palette.accent
            } else {
                draw::with_alpha(palette.accent, 140)
            };
            ui.pill(IN_USE, (control.x(), center_y), pill_accent);
        }
        let button = Rect::new_clamped(
            control.right() - button,
            control.y(),
            button,
            CONTROL_HEIGHT,
        );
        ui.button_or_disabled(button, toggle, enabled.then_some(Action::TogglePicker));
        if enabled && self.picker_open {
            self.image_picker(ui, left, y + TALL_ROW_HEIGHT, width, custom);
        }
        card.bottom()
    }

    /// The images in Documents, one row each, from `y`.
    fn image_picker(&self, ui: &mut Ui<'_, Action>, left: i32, y: i32, width: i32, custom: bool) {
        let palette = ui.palette;
        if self.images.is_empty() {
            let note = format!(
                "No PNG or WebP images in {} yet",
                self.documents().display()
            );
            ui.label_centered(
                &note,
                (left + CARD_INSET, y + 17),
                CAPTION,
                palette.text_muted,
                width - 2 * CARD_INSET,
            );
        }
        for ((index, path), top) in self.images.iter().enumerate().zip((y..).step_by(36)) {
            let rect = Rect::new_clamped(left + 8, top, width - 16, 34);
            let hovered = ui.hit(rect, Action::Image(index));
            let chosen = custom && self.picked.as_ref() == Some(path);
            if chosen || hovered {
                ui.fill(rect, to_f32(CONTROL_RADIUS), palette.hover);
            }
            let name = path
                .file_name()
                .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
            ui.label_centered(
                &name,
                (rect.x() + 12, rect.y() + 17),
                BODY,
                palette.text,
                rect.width() - 44,
            );
            if chosen {
                ui.check(
                    (to_f32(rect.right() - 18), to_f32(rect.y() + 17)),
                    12.0,
                    palette.accent,
                );
            }
        }
    }

    fn desktop(&self, ui: &mut Ui<'_, Action>, left: i32, y: i32, width: i32) -> i32 {
        let style = &self.style;
        let locked = self.info.locked;
        let y = ui.section("Taskbar", left, y, width);
        ui.card(Rect::new_clamped(left, y, width, 2 * ROW_HEIGHT));
        let options = ["Bottom", "Top", "Hidden"];
        let size = (ui.segmented_width(&options, &[]), CONTROL_HEIGHT);
        let control = ui.row_or_disabled((left, y), width, "Position", None, size, !locked.taskbar);
        let selected = self.drawn_position(Action::Taskbar(style.taskbar));
        let taskbar_action =
            |index| Action::Taskbar(TASKBAR_POSITIONS.get(index).copied().unwrap_or_default());
        ui.segmented_or_disabled(
            control,
            &options,
            &[],
            selected,
            (!locked.taskbar).then_some(&taskbar_action),
        );
        let y = y + ROW_HEIGHT;
        ui.divider(left + CARD_INSET, y, width - 2 * CARD_INSET);
        let control = ui.row_or_disabled(
            (left, y),
            width,
            "Show clock",
            None,
            TOGGLE_SIZE,
            !locked.clock,
        );
        let position = self.drawn_position(Action::Clock);
        ui.toggle_or_disabled(
            (control.x(), control.y()),
            position,
            (!locked.clock).then_some(Action::Clock),
        );
        let y = y + ROW_HEIGHT;

        let y = ui.section("Windows", left, y, width);
        ui.card(Rect::new_clamped(left, y, width, ROW_HEIGHT));
        let sides = [WindowControlsPosition::Right, WindowControlsPosition::Left];
        let options = ["Right", "Left"];
        let size = (ui.segmented_width(&options, &[]), CONTROL_HEIGHT);
        let control = ui.row_or_disabled(
            (left, y),
            width,
            "Window buttons",
            None,
            size,
            !locked.window_controls,
        );
        let selected = self.drawn_position(Action::Controls(style.window_controls));
        let controls_action =
            |index| Action::Controls(sides.get(index).copied().unwrap_or_default());
        ui.segmented_or_disabled(
            control,
            &options,
            &[],
            selected,
            (!locked.window_controls).then_some(&controls_action),
        );
        y + ROW_HEIGHT
    }

    fn about(&self, ui: &mut Ui<'_, Action>, left: i32, y: i32, width: i32) -> i32 {
        let palette = ui.palette;
        let y = y + PAGE_TITLE_GAP;
        let header = Rect::new_clamped(left, y, width, HEADER_HEIGHT);
        ui.card(header);
        let text_x = left + CARD_INSET;
        let room = width - 2 * CARD_INSET;
        let name_y = y + CARD_INSET + HERO_LINE / 2;
        let name_width = ui.label_centered("Hotseat", (text_x, name_y), HERO, palette.text, room);
        let version = format!("v{}", self.info.version);
        ui.pill(&version, (text_x + name_width + 8, name_y), palette.accent);
        ui.label_centered(
            "Isolated microVM desktops for AI agents, with instant human takeover.",
            (text_x, header.bottom() - CARD_INSET - CAPTION_LINE / 2),
            CAPTION,
            palette.text_muted,
            room,
        );
        let system = [
            ("Version", self.info.version.clone()),
            ("Architecture", std::env::consts::ARCH.to_owned()),
            ("User", self.user.clone()),
            ("Home folder", self.info.files_dir.display().to_string()),
            ("Installed apps", self.info.apps_count.to_string()),
        ];
        let y = ui.section("System", left, header.bottom(), width);
        ui.info_card(left, y, width, &system)
    }
}

/// A preset's thumbnail in `tile` with its name under it, clickable with
/// its name, ringed and badged in the accent when `chosen`.
fn wallpaper_tile(
    ui: &mut Ui<'_, Action>,
    tile: Rect,
    preset: WallpaperPreset,
    thumbnail: &Pixmap,
    chosen: bool,
    enabled: bool,
) {
    let palette = ui.palette;
    let name_line = tile.bottom() + TILE_NAME_GAP + 8;
    let hit = Rect::new_clamped(tile.x(), tile.y(), tile.width(), name_line + 8 - tile.y());
    let hovered = enabled && ui.hit(hit, Action::Wallpaper(preset));
    let transform = ui.transform();
    let radius = to_f32(CONTROL_RADIUS);
    draw::image_rounded(
        ui.pixmap(),
        thumbnail,
        (tile.x(), tile.y()),
        tile,
        [radius; 4],
        transform,
    );
    if !enabled {
        let wash = if chosen { 40 } else { 110 };
        ui.fill(tile, radius, draw::with_alpha(palette.card, wash));
    }
    ui.outline(tile, radius, palette.border);
    let ring = match (chosen, hovered) {
        (true, _) if enabled => Some(palette.accent),
        (true, _) => Some(draw::with_alpha(palette.accent, 120)),
        (false, true) => Some(draw::with_alpha(palette.text, 38)),
        (false, false) => None,
    };
    // The ring, 4 pixels out, keeps the tile's corners concentric.
    if let Some(ring) = ring {
        let ring_radius = to_f32(CONTROL_RADIUS + 4);
        draw::stroke_rounded(
            ui.pixmap(),
            tile.outset(4),
            [ring_radius; 4],
            2.0,
            ring,
            transform,
        );
    }
    let name = preset_name(preset);
    let (style, color) = if !enabled {
        if chosen {
            (CAPTION_STRONG, palette.text_muted)
        } else {
            (CAPTION, draw::with_alpha(palette.text_muted, 120))
        }
    } else if chosen {
        (CAPTION_STRONG, palette.text)
    } else {
        (CAPTION, palette.text_muted)
    };
    let name_width = ui.text_width(name, style).min(tile.width());
    ui.label_centered(
        name,
        (tile.x() + (tile.width() - name_width) / 2, name_line),
        style,
        color,
        tile.width(),
    );
}

/// From a swatch's center to its ring's edge, and from one swatch's center
/// to the next.
const SWATCH_REACH: i32 = SWATCH_RADIUS + SWATCH_RING;
const SWATCH_PITCH: i32 = 2 * SWATCH_RADIUS + SWATCH_GAP;

/// The accent swatches' width in a row, their rings included.
fn swatches_width() -> i32 {
    let count = i32::try_from(ACCENTS.len()).unwrap_or(0);
    (count - 1) * SWATCH_PITCH + 2 * SWATCH_REACH
}

/// Whether the accent swatches go beside their row's title in a card
/// `width` wide: not when they'd take more than half of it, which leaves
/// the title too little room.
fn swatches_beside(width: i32) -> bool {
    2 * swatches_width() <= width - 2 * CARD_INSET
}

/// The accent color row at `at`, the swatches at the right when `beside`
/// and on a line of their own under the title otherwise, with the
/// `active` one ringed; returns where it ends.
fn accents(
    ui: &mut Ui<'_, Action>,
    (left, y): (i32, i32),
    width: i32,
    beside: bool,
    active: Option<usize>,
    enabled: bool,
) -> i32 {
    let description = Some("Selection, focus and highlights");
    let (first, pitch, bottom) = if beside {
        let size = (swatches_width(), 2 * SWATCH_RADIUS);
        let control = ui.row_or_disabled((left, y), width, "Accent", description, size, enabled);
        let first = (control.x() + SWATCH_REACH, control.y() + SWATCH_RADIUS);
        (first, SWATCH_PITCH, y + TALL_ROW_HEIGHT)
    } else {
        ui.row_or_disabled((left, y), width, "Accent", description, (0, 0), enabled);
        // Closer together when the card is too narrow even for that.
        let gaps = i32::try_from(ACCENTS.len() - 1).unwrap_or(1).max(1);
        let room = width - 2 * CARD_INSET - 2 * SWATCH_REACH;
        let bottom = y + TALL_ROW_HEIGHT + SWATCH_LINE;
        let first = (
            left + CARD_INSET + SWATCH_REACH,
            bottom - CARD_INSET - SWATCH_REACH,
        );
        (first, SWATCH_PITCH.min(room.max(0) / gaps), bottom)
    };
    for ((index, color), column) in ACCENTS.iter().enumerate().zip(0..) {
        let center = (first.0 + column * pitch, first.1);
        let chosen = active == Some(index);
        let color = accent_color(*color);
        ui.swatch_or_disabled(
            center,
            SWATCH_RADIUS,
            color,
            chosen,
            enabled.then_some(Action::Accent(index)),
        );
    }
    bottom
}

fn preset_name(preset: WallpaperPreset) -> &'static str {
    match preset {
        WallpaperPreset::Mist => "Mist",
        WallpaperPreset::Mesh => "Mesh",
        WallpaperPreset::Dunes => "Dunes",
        WallpaperPreset::Arcs => "Arcs",
    }
}

#[cfg(test)]
mod tests {
    use hotseat_proto::Viewport;

    use super::*;
    use crate::shell::TextRenderer;

    fn info() -> ShellInfo {
        ShellInfo {
            theme: Theme::default(),
            scheme: ColorScheme::Light,
            locked: crate::shell::LockedTheme::default(),
            viewport: Viewport::default(),
            xwayland_active: false,
            files_dir: PathBuf::from("/home/seat"),
            apps_count: 3,
            browser: String::new(),
            version: "0.0.0".to_owned(),
        }
    }

    fn draw(view: &mut SettingsView) {
        draw_at(view, super::super::WINDOW_SIZE);
    }

    fn draw_at(view: &mut SettingsView, (width, height): (u32, u32)) {
        let mut pixmap = Pixmap::new(width, height).expect("pixmap");
        let mut labels = LabelCache::new(TextRenderer::bitmap());
        view.on_resize(width, height);
        view.render(&mut pixmap, &mut labels, width, height);
    }

    /// At 2x the page is the 1x page in twice the pixels, with its click
    /// targets where they were.
    #[test]
    fn a_2x_page_is_the_1x_page_in_twice_the_pixels() {
        let (width, height) = super::super::WINDOW_SIZE;
        let render = |scale: u32| {
            let mut view = SettingsView::new(info(), "seat".to_owned());
            let mut pixmap = Pixmap::new(width * scale, height * scale).expect("pixmap");
            let mut labels = LabelCache::new(TextRenderer::bitmap());
            labels.set_scale(i32::try_from(scale).expect("scale"));
            view.on_resize(width, height);
            view.render(&mut pixmap, &mut labels, width, height);
            (pixmap, view.hits)
        };
        let (once, once_hits) = render(1);
        let (twice, twice_hits) = render(2);
        assert_eq!(twice_hits, once_hits);
        draw::assert_2x_shows_1x(&twice, &once);
    }

    /// Turns the wheel by `delta` and lets the page glide all the way.
    fn wheel(view: &mut SettingsView, delta: f32) -> bool {
        let moved = view.on_scroll(0, 0, (0.0, delta), true);
        view.scroll.advance(Instant::now() + Duration::from_secs(1));
        moved
    }

    /// Where the page has scrolled to.
    fn scrolled(view: &SettingsView) -> i32 {
        view.scroll.offset()
    }

    /// Clicks the first target for `action`, scrolling down to it from
    /// the top as a person would.
    fn click(view: &mut SettingsView, action: Action) {
        view.scroll.jump_to(0.0);
        let rect = loop {
            draw(view);
            if let Some(&(rect, _)) = view.hits.iter().find(|(_, hit)| *hit == action) {
                break rect;
            }
            assert!(wheel(view, 120.0), "{action:?} is never on screen");
        };
        let (x, y) = (rect.x() + rect.width() / 2, rect.y() + rect.height() / 2);
        view.on_pointer(PointerEvent::Motion { x, y });
        assert!(view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 }));
        view.on_pointer(PointerEvent::Release { x, y });
    }

    #[test]
    fn clicks_change_the_theme_in_light_and_dark() {
        let mut view = SettingsView::new(info(), "seat".to_owned());
        click(&mut view, Action::Mode(ColorScheme::Dark));
        click(&mut view, Action::Wallpaper(WallpaperPreset::Arcs));
        click(&mut view, Action::Accent(5));
        assert_eq!(view.style.scheme, ColorScheme::Dark);
        assert_eq!(
            view.style.wallpaper,
            Wallpaper::Preset(WallpaperPreset::Arcs)
        );
        assert_eq!(view.style.palette.accent, accent_color(0xE1_1D48));
        click(&mut view, Action::Mode(ColorScheme::Light));
        assert_eq!(
            view.style.wallpaper,
            Wallpaper::Preset(WallpaperPreset::Arcs)
        );
        assert_eq!(view.style.palette.accent, accent_color(0xE1_1D48));

        click(&mut view, Action::Section(Section::Desktop));
        click(&mut view, Action::Taskbar(TaskbarPosition::Top));
        click(&mut view, Action::Clock);
        assert!(view.animating(), "the switch slides");
        click(&mut view, Action::Controls(WindowControlsPosition::Left));
        assert_eq!(view.style.taskbar, TaskbarPosition::Top);
        assert!(!view.style.clock);
        assert_eq!(view.style.window_controls, WindowControlsPosition::Left);
    }

    /// A new accent eases in from the one drawn before, and settles.
    #[test]
    fn a_clicked_accent_eases_in() {
        let mut view = SettingsView::new(info(), "seat".to_owned());
        let blue = view.palette(Instant::now()).accent;
        click(&mut view, Action::Accent(5));
        let rose = accent_color(0xE1_1D48);
        let start = Instant::now();
        assert_eq!(view.palette(start).accent, blue, "it sets off from blue");
        let midway = view.palette(start + ACCENT_FADE / 2).accent;
        assert!(
            midway.red() > blue.red() && midway.red() < rose.red(),
            "between the two: {midway:?}"
        );
        let settled = view.palette(start + ACCENT_FADE);
        assert_eq!(settled.accent, rose);
        assert_eq!(settled, view.style.palette, "on the accent's text too");
    }

    #[test]
    fn a_picked_image_that_is_not_webp_is_refused_with_a_notice() {
        let home = std::env::temp_dir().join(format!("hotseat-picker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let files = home.join("Documents");
        std::fs::create_dir_all(&files).expect("files");
        let mut view = SettingsView::new(
            ShellInfo {
                files_dir: home.clone(),
                ..info()
            },
            "seat".to_owned(),
        );
        std::fs::write(files.join("photo.webp"), "not an image").expect("image");
        click(&mut view, Action::TogglePicker);
        assert_eq!(view.images, [files.join("photo.webp")], "listed on opening");
        click(&mut view, Action::Image(0));
        assert!(view.notice.is_some());
        assert_eq!(view.style.wallpaper, Wallpaper::default());

        draw_at(&mut view, (780, 360));
        assert!(wheel(&mut view, 10_000.0), "scrolled to the end");
        draw_at(&mut view, (780, 360));
        let (x, y) = view
            .hits
            .iter()
            .find(|(_, hit)| *hit == Action::TogglePicker)
            .map(|(rect, _)| (rect.x() + 1, rect.y() + 1))
            .expect("the picker's button is on screen");
        view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
        view.on_pointer(PointerEvent::Release { x, y });
        assert!(!view.picker_open);
        let scroll = scrolled(&view);
        draw_at(&mut view, (780, 360));
        assert_eq!(
            scroll,
            view.content_height - 360,
            "at once at the shorter page's end"
        );
        std::fs::remove_dir_all(&home).expect("cleans up");
    }

    #[test]
    fn focusing_settings_again_shows_what_changed_outside_it() {
        use std::io::{BufRead, BufReader, Write};

        use crate::shell_ipc::{ShellResponse, socket_path};

        let dir = std::env::temp_dir().join(format!("hotseat-refresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = socket_path(&dir);
        let listener = std::os::unix::net::UnixListener::bind(&path).expect("binds");
        // The host switched to dark and the viewer's window grew.
        let changed = ShellInfo {
            theme: Theme::Mode(ColorScheme::Dark),
            scheme: ColorScheme::Dark,
            viewport: Viewport {
                width: 1920,
                height: 1080,
                dpr: 2.0,
            },
            ..info()
        };
        let mut answer = serde_json::to_vec(&ShellResponse::Info(changed.clone())).expect("json");
        answer.push(b'\n');
        let desktop = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accepts");
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            while reader.read_line(&mut request).expect("reads") > 0 {
                reader.get_mut().write_all(&answer).expect("answers");
                request.clear();
            }
        });
        let client = ShellClient::connect(&path).expect("connects");
        let mut view = SettingsView::new(info(), "seat".to_owned()).with_client(client);
        view.section = Section::About;
        assert!(!view.on_focus(false), "losing focus reads nothing");
        assert_eq!(view.style.scheme, ColorScheme::Light);

        assert!(view.on_focus(true), "draws again");
        assert_eq!(view.info.viewport, changed.viewport);
        assert_eq!(view.style.scheme, ColorScheme::Dark);
        let (width, height) = super::super::WINDOW_SIZE;
        let mut pixmap = Pixmap::new(width, height).expect("pixmap");
        let mut labels = LabelCache::new(TextRenderer::bitmap());
        view.render(&mut pixmap, &mut labels, width, height);
        let sheet = pixmap
            .pixel(width - 4, height - 4)
            .expect("pixel")
            .demultiply();
        let dark = ShellStyle::resolve(&Theme::Mode(ColorScheme::Dark)).palette;
        assert_eq!(sheet, dark.sheet, "drawn in the host's new scheme");
        assert!(!view.on_focus(true), "nothing changed since");

        drop(view);
        desktop.join().expect("the desktop ran");
        std::fs::remove_dir_all(&dir).expect("cleans up");
    }

    #[test]
    fn tab_and_enter_or_space_change_a_setting_without_the_pointer() {
        let mut view = SettingsView::new(info(), "seat".to_owned());
        draw(&mut view);
        // Mode's Light, then Dark: the page's first two controls.
        assert!(view.on_key(KEY_TAB, true, 0));
        assert_eq!(view.focus, Some(Action::Mode(ColorScheme::Light)));
        assert!(view.on_key(KEY_TAB, true, 0));
        assert!(view.on_key(KEY_ENTER, true, 0));
        assert_eq!(view.style.scheme, ColorScheme::Dark);

        draw(&mut view);
        assert!(view.on_key(KEY_TAB, true, SHIFT), "Shift+Tab goes back");
        assert!(view.on_key(KEY_SPACE, true, 0));
        assert_eq!(view.style.scheme, ColorScheme::Light);

        assert!(view.on_key(KEY_DOWN, true, 0));
        assert_eq!(view.focus, None, "a new section starts unfocused");
        assert!(!view.on_key(KEY_ENTER, true, 0), "nothing to press");
    }

    #[test]
    fn accent_swatches_stay_in_their_card_in_the_narrowest_window() {
        let mut view = SettingsView::new(info(), "seat".to_owned());
        draw_at(&mut view, (480, 360));
        // The narrowest window: a 200 pixel sidebar and a 232 pixel card.
        let (left, right) = (200 + PAGE_PADDING, 480 - PAGE_PADDING);
        let swatches: Vec<Rect> = view
            .hits
            .iter()
            .filter(|(_, action)| matches!(action, Action::Accent(_)))
            .map(|&(rect, _)| rect)
            .collect();
        assert_eq!(swatches.len(), ACCENTS.len());
        for rect in swatches {
            assert!(rect.x() >= left + CARD_INSET, "{rect:?}");
            assert!(rect.right() <= right - CARD_INSET, "{rect:?}");
            assert!(rect.bottom() <= 360, "{rect:?}");
        }
    }

    #[test]
    fn the_keyboard_moves_between_sections_and_the_wheel_scrolls() {
        let mut view = SettingsView::new(info(), "seat".to_owned());
        assert!(view.on_key(KEY_DOWN, true, 0));
        assert_eq!(view.section, Section::Desktop);
        assert!(!view.on_key(KEY_UP, false, 0));
        view.show(Section::Appearance);
        assert!(!view.on_key(KEY_UP, true, 0), "nothing above the first");
        for section in Section::ALL {
            view.show(section);
            draw(&mut view);
            assert!(!wheel(&mut view, 120.0), "{section:?} fits the window");
        }
        view.show(Section::Appearance);
        draw_at(&mut view, (780, 360));
        assert!(wheel(&mut view, 10_000.0), "a short window scrolls");
        assert_eq!(scrolled(&view), view.content_height - 360);
        assert!(!wheel(&mut view, 10.0), "at the end");
    }

    /// The wheel glides the page rather than jump it, and the page comes
    /// to rest exactly where the wheel sent it.
    #[test]
    fn the_wheel_glides_the_page_to_rest() {
        let mut view = SettingsView::new(info(), "seat".to_owned());
        draw_at(&mut view, (780, 360));
        assert!(view.on_scroll(0, 0, (0.0, 40.0), true));
        assert!(view.animating(), "it glides");
        assert_eq!(scrolled(&view), 0, "from where it was");
        view.scroll.advance(Instant::now() + Duration::from_secs(1));
        assert_eq!(scrolled(&view), 40);
        // A touchpad's scroll, already smooth, moves the page at once.
        assert!(view.on_scroll(0, 0, (0.0, 10.0), false));
        assert!(!view.animating());
        assert_eq!(scrolled(&view), 50);
        assert!(!view.animating(), "and rests");
        // A new section starts at its top at once.
        view.show(Section::Desktop);
        assert_eq!(scrolled(&view), 0);
        assert!(!view.animating());
    }

    /// A control acts when the button is let go on it, looks pressed while
    /// it is held there, and is let go when the pointer slides off first.
    #[test]
    fn a_control_acts_on_release_over_it_and_slid_off_is_let_go() {
        let mut view = SettingsView::new(info(), "seat".to_owned());
        draw(&mut view);
        let dark = Action::Mode(ColorScheme::Dark);
        let rect = view
            .hits
            .iter()
            .find(|(_, hit)| *hit == dark)
            .map(|&(rect, _)| rect)
            .expect("Dark");
        let (x, y) = (rect.x() + rect.width() / 2, rect.y() + rect.height() / 2);
        view.on_pointer(PointerEvent::Motion { x, y });
        assert!(view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 }));
        assert_eq!(view.style.scheme, ColorScheme::Light, "not yet");
        assert_eq!(view.cursor(), "pointer");
        view.on_pointer(PointerEvent::Motion { x: 1, y: 300 });
        assert!(view.on_pointer(PointerEvent::Release { x: 1, y: 300 }));
        assert_eq!(view.style.scheme, ColorScheme::Light, "slid off, let go");

        // Let go when the pointer leaves, by Escape, the window losing
        // focus or the section shown again, it doesn't act when released
        // on it after all.
        for cancel in 0..4 {
            view.on_pointer(PointerEvent::Motion { x, y });
            view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
            let section = view.section;
            let let_go = match cancel {
                0 => view.on_pointer(PointerEvent::Leave),
                1 => view.on_key(KEY_ESC, true, 0),
                2 => view.on_focus(false),
                _ => {
                    view.show(section);
                    view.pressed.is_none()
                }
            };
            assert!(let_go, "let go ({cancel})");
            view.on_pointer(PointerEvent::Motion { x, y });
            view.on_pointer(PointerEvent::Release { x, y });
            assert_eq!(view.style.scheme, ColorScheme::Light, "({cancel})");
        }

        view.on_pointer(PointerEvent::Motion { x, y });
        view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
        view.on_pointer(PointerEvent::Release { x, y });
        assert_eq!(view.style.scheme, ColorScheme::Dark);
        assert!(view.animating(), "the thumb slides to Dark");
        let (_, slide) = view.slide.expect("a slide");
        assert_eq!(
            slide.toward(1.0, Instant::now() + FAST),
            1.0,
            "and rests on it"
        );
    }

    #[test]
    fn narrowing_a_scrolled_window_clamps_and_redraws_in_place() {
        let home = std::env::temp_dir().join(format!("hotseat-resize-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let files = home.join("Documents");
        std::fs::create_dir_all(&files).expect("files");
        std::fs::write(files.join("a.png"), "placeholder").expect("file");
        let mut view = SettingsView::new(
            ShellInfo {
                files_dir: home.clone(),
                ..info()
            },
            "seat".to_owned(),
        );
        click(&mut view, Action::TogglePicker);
        draw_at(&mut view, (780, 360));
        assert!(wheel(&mut view, 10_000.0), "scrolled to the end");
        let wide_scroll = scrolled(&view);

        // Narrowing shrinks the 16:9 wallpaper tiles, reducing content height.
        let mut first = Pixmap::new(500, 360).expect("pixmap");
        let mut labels = LabelCache::new(TextRenderer::bitmap());
        view.on_resize(500, 360);
        view.render(&mut first, &mut labels, 500, 360);
        let first_hits = view.hits.clone();
        assert!(
            scrolled(&view) < wide_scroll,
            "scroll clamped for shorter page"
        );
        assert_eq!(scrolled(&view), (view.content_height - 360).max(0));

        // A second render at the same size must match the first frame pixel-for-pixel
        // and hit-for-hit, proving the first frame already drew at the clamped offset.
        let mut second = Pixmap::new(500, 360).expect("pixmap");
        view.render(&mut second, &mut labels, 500, 360);
        assert_eq!(first_hits, view.hits);
        assert_eq!(first.data(), second.data());
        std::fs::remove_dir_all(&home).expect("cleans up");
    }

    #[test]
    fn host_theme_updates_refresh_focused_settings_and_toggles() {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::{Arc, Mutex};

        use crate::shell_ipc::{ShellResponse, socket_path};

        let dir = std::env::temp_dir().join(format!("hotseat-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = socket_path(&dir);
        let listener = std::os::unix::net::UnixListener::bind(&path).expect("binds");

        let host_theme = Theme::Config(Box::new(ThemeConfig {
            clock: Some(false),
            font: Some("DejaVu Serif".to_owned()),
            ..ThemeConfig::default()
        }));
        let current = Arc::new(Mutex::new(ShellInfo {
            theme: host_theme,
            ..info()
        }));
        let received = Arc::new(Mutex::new(Vec::<Theme>::new()));
        let server_state = Arc::clone(&current);
        let server_received = Arc::clone(&received);
        let desktop = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accepts");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            while reader.read_line(&mut line).expect("reads") > 0 {
                let request: ShellRequest = serde_json::from_str(&line).expect("request");
                let info = match request {
                    ShellRequest::GetInfo
                    | ShellRequest::Download { .. }
                    | ShellRequest::Open { .. }
                    | ShellRequest::OpenUrl { .. }
                    | ShellRequest::OpenTerminal { .. }
                    | ShellRequest::Preview { .. }
                    | ShellRequest::Launch { .. }
                    | ShellRequest::Handlers { .. }
                    | ShellRequest::SetDefaultHandler { .. }
                    | ShellRequest::AppRemoval { .. }
                    | ShellRequest::UninstallApp { .. }
                    | ShellRequest::Notify { .. } => server_state.lock().expect("lock").clone(),
                    ShellRequest::SetTheme { theme } => {
                        server_received.lock().expect("lock").push(theme.clone());
                        let mut guard = server_state.lock().expect("lock");
                        guard.theme = personalize(guard.theme.clone(), Some(&theme));
                        guard.clone()
                    }
                };
                let mut answer = serde_json::to_vec(&ShellResponse::Info(info)).expect("json");
                answer.push(b'\n');
                reader.get_mut().write_all(&answer).expect("answers");
                line.clear();
            }
        });

        // Settings starts with stale local state (clock: true, default font)
        // while the host already changed to clock: false + DejaVu Serif.
        let client = ShellClient::connect(&path).expect("connects");
        let mut view = SettingsView::new(info(), "seat".to_owned()).with_client(client);
        view.section = Section::Desktop;
        assert!(view.style.clock);
        assert_eq!(view.font(), None);

        // Clicking the clock toggle without losing focus must refresh first and
        // toggle the live `false` to `true`, rather than sending `false` again.
        click(&mut view, Action::Clock);
        assert!(view.style.clock);
        assert_eq!(view.font(), Some("DejaVu Serif"));
        let sent = received.lock().expect("lock");
        assert_eq!(sent.len(), 1);
        assert_eq!(theme_config(&sent[0]).clock, Some(true));
        drop(sent);

        // A later out-of-band host change is picked up on compositor configure
        // even while Settings keeps keyboard focus.
        current.lock().expect("lock").theme = Theme::Mode(ColorScheme::Dark);
        assert!(view.on_configure(), "refreshed from host update");
        assert_eq!(view.style.scheme, ColorScheme::Dark);
        assert!(!view.on_configure(), "unchanged on second configure");

        drop(view);
        desktop.join().expect("the desktop ran");
        std::fs::remove_dir_all(&dir).expect("cleans up");
    }

    #[test]
    fn reduce_motion_toggles_and_settles_controls_accent_and_scroll() {
        let mut view = SettingsView::new(info(), "seat".to_owned());
        draw(&mut view);
        assert!(
            view.content_height <= i32::try_from(super::super::WINDOW_SIZE.1).expect("height"),
            "Appearance with Motion fits in the default window without scrolling ({})",
            view.content_height
        );
        assert!(!view.style.reduced_motion);

        // Turning Reduce motion on settles immediately without sliding.
        click(&mut view, Action::ReducedMotion);
        assert!(view.style.reduced_motion);
        assert!(!view.animating(), "turning Reduce motion on snaps cleanly");

        // Changing mode, accent, and wheel-scrolling all settle without animating.
        click(&mut view, Action::Mode(ColorScheme::Dark));
        assert_eq!(view.style.scheme, ColorScheme::Dark);
        assert!(!view.animating());

        click(&mut view, Action::Accent(5));
        let now = Instant::now();
        let palette = view.palette(now);
        assert_eq!(palette.accent, view.style.palette.accent);
        assert!(!view.animating());

        draw_at(&mut view, (780, 320));
        assert!(view.on_scroll(0, 0, (0.0, 120.0), true));
        assert!(!view.animating(), "wheel scroll jumps directly");
        assert_eq!(scrolled(&view), 120);

        // Turning Reduce motion back off restores the toggle to false.
        click(&mut view, Action::ReducedMotion);
        assert!(!view.style.reduced_motion);
    }

    #[test]
    fn locked_settings_are_disabled_and_ignore_interaction() {
        let mut locked_info = info();
        locked_info.theme = Theme::Config(Box::new(ThemeConfig {
            locked: Some(true),
            mode: Some(ColorScheme::Dark),
            reduced_motion: Some(true),
            taskbar: Some(TaskbarPosition::Bottom),
            clock: Some(false),
            dark: Some(ThemePalette {
                wallpaper: Some(Wallpaper::Preset(WallpaperPreset::Dunes)),
                ..ThemePalette::default()
            }),
            ..ThemeConfig::default()
        }));
        locked_info.scheme = ColorScheme::Dark;
        locked_info.locked =
            crate::shell::LockedTheme::from_host(&locked_info.theme, ColorScheme::Dark);

        let mut view = SettingsView::new(locked_info, "seat".to_owned());
        draw(&mut view);
        // Locked controls produce no hit targets, while unlocked Accent stays interactive.
        assert!(
            !view.hits.iter().any(|(_, action)| matches!(
                action,
                Action::Mode(_)
                    | Action::Wallpaper(_)
                    | Action::TogglePicker
                    | Action::ReducedMotion
            )),
            "locked Appearance controls are not clickable"
        );
        assert!(
            view.hits
                .iter()
                .any(|(_, action)| matches!(action, Action::Accent(_))),
            "unlocked Accent remains interactive"
        );
        // Direct calls to act() on locked controls are ignored too.
        view.act(Action::Mode(ColorScheme::Light));
        view.act(Action::ReducedMotion);
        assert_eq!(view.style.scheme, ColorScheme::Dark);
        assert!(view.style.reduced_motion);

        // Desktop section disables locked Taskbar and Clock while keeping Window buttons enabled.
        view.show(Section::Desktop);
        draw(&mut view);
        assert!(
            !view
                .hits
                .iter()
                .any(|(_, action)| matches!(action, Action::Taskbar(_) | Action::Clock))
        );
        assert!(
            view.hits
                .iter()
                .any(|(_, action)| matches!(action, Action::Controls(_)))
        );
    }
}
