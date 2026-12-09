//! Settings' window: a sidebar of sections on the base surface, and the
//! chosen section's cards on a content sheet that scrolls, drawn in the
//! desktop's own theme.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use hotseat_proto::{
    ColorScheme, CornerRadius, HexColor, TaskbarPosition, Theme, ThemeConfig, ThemePalette,
    Wallpaper, WallpaperPreset, WindowControlsPosition,
};
use tiny_skia::{Color, ColorU8, PathBuilder, Pixmap, Transform};

use crate::damage::Rect;
use crate::shell::{ShellStyle, to_f32};
use crate::shell_ipc::{ShellClient, ShellInfo, ShellRequest, personalize, theme_config};
use crate::ui::draw::{self, BADGE, BODY, CAPTION, HERO, LabelCache, PAGE_TITLE};
use crate::ui::wallpaper;
use crate::ui::widgets::{CONTROL_HEIGHT, CONTROL_RADIUS, NAV_ITEM_HEIGHT, TOGGLE_SIZE, Ui};
use crate::ui::window::{AppView, PointerEvent};

/// The sidebar's width.
const SIDEBAR: i32 = 220;
/// The content sheet's top-left corner radius.
const SHEET_RADIUS: f32 = 8.0;
/// The sheet's padding at its sides and top.
const PADDING: i32 = 32;
const TOP: i32 = 28;
/// The widest the sheet's cards grow.
const MAX_CONTENT: i32 = 680;
/// A card row's height with a title, with a description under it, and a
/// read-only row's; and a row's inner padding.
const ROW: i32 = 52;
const TALL_ROW: i32 = 60;
const INFO_ROW: i32 = 40;
const INSET: i32 = 16;
/// The gap between sections.
const SECTION_GAP: i32 = 24;
/// The gap between wallpaper tiles.
const TILE_GAP: i32 = 12;
/// An accent swatch's radius.
const SWATCH_RADIUS: i32 = 9;
/// How long a toggle's knob slides.
const SLIDE: Duration = Duration::from_millis(120);
/// The Linux input codes of the arrow keys that move between sections.
const KEY_UP: u32 = 103;
const KEY_DOWN: u32 = 108;

/// The accent colors offered, by name.
const ACCENTS: [(&str, u32); 7] = [
    ("Blue", 0x25_63EB),
    ("Indigo", 0x4F_46E5),
    ("Violet", 0x7C_3AED),
    ("Emerald", 0x05_9669),
    ("Amber", 0xD9_7706),
    ("Rose", 0xE1_1D48),
    ("Slate", 0x47_5569),
];
/// The corner radii offered, by name.
const RADII: [(&str, u8); 4] = [("Sharp", 0), ("Subtle", 8), ("Rounded", 12), ("Soft", 16)];

/// A part of Settings, in the sidebar's order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    /// Light or dark, wallpaper and accent.
    Appearance,
    /// Taskbar and windows.
    Desktop,
    /// The screen.
    Display,
    /// The Seat itself.
    About,
}

impl Section {
    const ALL: [Self; 4] = [Self::Appearance, Self::Desktop, Self::Display, Self::About];

    const fn title(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::Desktop => "Desktop",
            Self::Display => "Display",
            Self::About => "About",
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
    Taskbar(TaskbarPosition),
    Controls(WindowControlsPosition),
    Radius(u8),
    Clock,
    ModeIndicator,
}

/// Settings' state and drawing.
#[derive(Debug)]
pub struct SettingsView {
    info: ShellInfo,
    style: ShellStyle,
    section: Section,
    /// WebP images in the files folder a person can pick, listed each
    /// time the picker opens.
    images: Vec<PathBuf>,
    /// The image last picked, while it is the wallpaper.
    picked: Option<PathBuf>,
    picker_open: bool,
    user: String,
    client: Option<ShellClient>,
    /// Why the last change failed.
    notice: Option<&'static str>,
    pointer: Option<(i32, i32)>,
    hits: Vec<(Rect, Action)>,
    scroll: i32,
    /// The pane's content height and the window's, from the last frame.
    content_height: i32,
    height: i32,
    /// The presets drawn small, for a scheme and size.
    thumbnails: Option<(ColorScheme, (u32, u32), Vec<Pixmap>)>,
    /// The toggle last clicked, and when, while its knob slides.
    slide: Option<(Action, Instant)>,
}

impl SettingsView {
    /// Settings for a desktop described by `info`, run by `user`. Without
    /// a client, changes apply to the view alone.
    #[must_use]
    pub fn new(info: ShellInfo, user: String) -> Self {
        Self {
            style: ShellStyle::resolve(&info.theme),
            info,
            section: Section::Appearance,
            images: Vec::new(),
            picked: None,
            picker_open: false,
            user,
            client: None,
            notice: None,
            pointer: None,
            hits: Vec::new(),
            scroll: 0,
            content_height: 0,
            height: 0,
            thumbnails: None,
            slide: None,
        }
    }

    /// Applies changes to the desktop through `client`.
    #[must_use]
    pub fn with_client(mut self, client: ShellClient) -> Self {
        self.client = Some(client);
        self
    }

    /// Shows `section`.
    pub fn show(&mut self, section: Section) {
        self.section = section;
        self.scroll = 0;
    }

    fn act(&mut self, action: Action) {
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
                    self.notice =
                        Some("That image can't be used: pick a WebP image of 512 KiB or less.");
                    return;
                };
                set_palettes(&mut config, |palette| {
                    palette.wallpaper = Some(image.clone());
                });
            }
            Action::Accent(index) => {
                let Some(accent) = ACCENTS
                    .get(index)
                    .and_then(|(_, rgb)| format!("#{rgb:06X}").parse::<HexColor>().ok())
                else {
                    return;
                };
                set_palettes(&mut config, |palette| palette.accent = Some(accent.clone()));
                config.accent = Some(accent);
            }
            Action::Taskbar(position) => config.taskbar = Some(position),
            Action::Controls(position) => config.window_controls = Some(position),
            Action::Radius(radius) => config.radius = CornerRadius::try_from(radius).ok(),
            Action::Clock => config.clock = Some(!self.style.clock),
            Action::ModeIndicator => config.mode_indicator = Some(!self.style.mode_indicator),
        }
        let picked = match action {
            Action::Image(index) => self.images.get(index).cloned(),
            Action::Wallpaper(_) => None,
            _ => self.picked.clone(),
        };
        self.set_theme(Theme::Config(Box::new(config)));
        if self.notice.is_none() {
            self.picked = picked;
            if matches!(action, Action::Clock | Action::ModeIndicator) {
                self.slide = Some((action, Instant::now()));
            }
        }
    }

    /// Opens the image picker on the files folder as it is now, or closes
    /// it, keeping the page scrolled within what is left of it.
    fn toggle_picker(&mut self) {
        let open = self.picker_height();
        self.picker_open = !self.picker_open;
        if self.picker_open {
            self.images = super::wallpaper_images(&self.info.files_dir);
        } else {
            self.content_height -= open - self.picker_height();
            self.scroll_by(0);
        }
    }

    /// The picker's part of the wallpaper card: its row, and its list
    /// while open.
    fn picker_height(&self) -> i32 {
        if self.picker_open {
            let listed = i32::try_from(self.images.len().max(1)).unwrap_or(i32::MAX);
            TALL_ROW
                .saturating_add(listed.saturating_mul(36))
                .saturating_add(8)
        } else {
            TALL_ROW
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

    fn scroll_by(&mut self, delta: i32) -> bool {
        let max = (self.content_height - self.height).max(0);
        let scroll = (self.scroll + delta).clamp(0, max);
        let changed = scroll != self.scroll;
        self.scroll = scroll;
        changed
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
            .position(|(_, rgb)| accent.as_str().eq_ignore_ascii_case(&format!("#{rgb:06X}")))
    }

    /// Where the toggle for `action` draws its knob: at `on`, or on its
    /// way there for [`SLIDE`] after a click, easing out.
    fn toggle_position(&self, action: Action, on: bool) -> f32 {
        let target = if on { 1.0 } else { 0.0 };
        match self.slide {
            Some((slid, at)) if slid == action && at.elapsed() < SLIDE => {
                let progress = at.elapsed().as_secs_f32() / SLIDE.as_secs_f32();
                let eased = 1.0 - (1.0 - progress).powi(3);
                (1.0 - target) + (2.0 * target - 1.0) * eased
            }
            _ => target,
        }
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

fn background(color: ColorU8) -> Color {
    Color::from_rgba8(color.red(), color.green(), color.blue(), color.alpha())
}

impl AppView for SettingsView {
    fn title(&self) -> &'static str {
        "Settings"
    }

    fn app_id(&self) -> &'static str {
        "hotseat-settings"
    }

    fn render(&mut self, pixmap: &mut Pixmap, labels: &mut LabelCache, width: u32, height: u32) {
        let (width, height) = (
            i32::try_from(width).unwrap_or(i32::MAX),
            i32::try_from(height).unwrap_or(i32::MAX),
        );
        self.height = height;
        let palette = self.style.palette;
        // The base surface, matching the titlebar above it, and the
        // content sheet on it: its top-left corner round, its top and left
        // edges a hairline.
        pixmap.fill(background(palette.surface));
        let sidebar = SIDEBAR.min(width / 2);
        let pane = Rect::new_clamped(sidebar, 0, width - sidebar, height);
        let identity = Transform::identity();
        let sheet = [SHEET_RADIUS, 0.0, 0.0, 0.0];
        draw::fill_rounded(pixmap, pane, sheet, palette.sheet, identity);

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
            );
            self.sidebar(&mut ui, sidebar);
        }
        let mut ui = Ui::new(
            pixmap,
            labels,
            palette,
            (0, 0),
            pane,
            self.pointer,
            &mut hits,
        );
        let content = (pane.width() - 2 * PADDING).clamp(1, MAX_CONTENT);
        let left = pane.x() + PADDING;
        let bottom = self.page(&mut ui, left, TOP - self.scroll, content);
        self.content_height = bottom + self.scroll + TOP;
        ui.scrollbar(pane, self.scroll, self.content_height);
        // The sheet's edge goes over cards scrolled under its top.
        let edge = Rect::new_clamped(sidebar, 0, pane.width() + 1, height + 1);
        draw::stroke_rounded(pixmap, edge, sheet, 1.0, palette.border, identity);
        self.hits = hits;
        let max = (self.content_height - height).max(0);
        if self.scroll > max {
            self.scroll = max;
        }
    }

    fn on_pointer(&mut self, event: PointerEvent) -> bool {
        let before = self.hovered();
        match event {
            PointerEvent::Motion { x, y } => self.pointer = Some((x, y)),
            PointerEvent::Leave => self.pointer = None,
            PointerEvent::Press { x, y } => {
                self.pointer = Some((x, y));
                if let Some(action) = self.hovered() {
                    self.act(action);
                    return true;
                }
            }
            PointerEvent::Release { .. } => {}
        }
        self.hovered() != before
    }

    fn on_scroll(&mut self, _x: i32, _y: i32, delta: f32) -> bool {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "float to int casts saturate, and a wheel step is small"
        )]
        let delta = delta.round() as i32;
        self.scroll_by(delta)
    }

    fn on_key(&mut self, key: u32, pressed: bool, _modifiers: u32) -> bool {
        let step: isize = match key {
            KEY_UP if pressed => -1,
            KEY_DOWN if pressed => 1,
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
        self.scroll_by(0);
    }

    fn animating(&self) -> bool {
        self.slide.is_some_and(|(_, at)| at.elapsed() < SLIDE)
    }
}

// ---- Drawing ------------------------------------------------------------------

impl SettingsView {
    /// The sidebar's entries on the base surface, from the top.
    fn sidebar(&self, ui: &mut Ui<'_, Action>, width: i32) {
        let mut y = 8;
        for section in Section::ALL {
            let rect = Rect::new_clamped(8, y, width - 16, NAV_ITEM_HEIGHT);
            let color = ui.nav_item(
                rect,
                section.title(),
                section == self.section,
                Action::Section(section),
            );
            icon(
                ui.pixmap(),
                section,
                (rect.x() + 20, rect.y() + NAV_ITEM_HEIGHT / 2),
                color,
            );
            y += NAV_ITEM_HEIGHT + 2;
        }
    }

    /// Draws the current section from `top`; returns where it ends.
    fn page(&mut self, ui: &mut Ui<'_, Action>, left: i32, top: i32, width: i32) -> i32 {
        let palette = ui.palette;
        // The title's capitals start at `top`.
        ui.label_centered(
            self.section.title(),
            (left, top + 8),
            PAGE_TITLE,
            palette.text,
            width,
        );
        let mut y = top + 16;
        if let Some(notice) = self.notice {
            y += 16;
            let rect = Rect::new_clamped(left, y, width, 34);
            ui.fill(rect, 8.0, draw::with_alpha(palette.close, 30));
            ui.label_in(notice, rect.inset(12), CAPTION, palette.close, false);
            y += 34;
        }
        match self.section {
            Section::Appearance => self.appearance(ui, left, y, width),
            Section::Desktop => self.desktop(ui, left, y, width),
            Section::Display => self.display(ui, left, y, width),
            Section::About => self.about(ui, left, y, width),
        }
    }

    fn appearance(&mut self, ui: &mut Ui<'_, Action>, left: i32, y: i32, width: i32) -> i32 {
        let y = y + SECTION_GAP;
        ui.card(Rect::new_clamped(left, y, width, ROW + TALL_ROW));
        let options = ["Light", "Dark"];
        let size = (ui.segmented_width(&options), CONTROL_HEIGHT);
        let control = row(ui, (left, y), width, "Mode", None, size);
        let selected = usize::from(self.style.scheme == ColorScheme::Dark);
        ui.segmented(control, &options, selected, |index| {
            Action::Mode(if index == 0 {
                ColorScheme::Light
            } else {
                ColorScheme::Dark
            })
        });
        let y = y + ROW;
        ui.divider(left + INSET, y, width - 2 * INSET);
        let y = accents(ui, left, y, width, self.accent_index());
        let y = heading(ui, "Wallpaper", left, y + SECTION_GAP, width);
        self.wallpapers(ui, left, y, width)
    }

    /// The wallpaper card: the presets in one row, then a custom image
    /// and its picker. Returns where it ends.
    fn wallpapers(&mut self, ui: &mut Ui<'_, Action>, left: i32, y: i32, width: i32) -> i32 {
        let palette = ui.palette;
        let presets = i32::try_from(WallpaperPreset::ALL.len()).unwrap_or(1);
        let tile_width = (width - 2 * INSET - TILE_GAP * (presets - 1)) / presets;
        let tile_height = tile_width * 10 / 16;
        let tiles = INSET + tile_height + 54;
        let picker = self.picker_height();
        let card = Rect::new_clamped(left, y, width, tiles + picker);
        ui.card(card);
        let size = (
            u32::try_from(tile_width.max(1)).unwrap_or(1),
            u32::try_from(tile_height.max(1)).unwrap_or(1),
        );
        let thumbnails: Vec<Pixmap> = self.thumbnails(size).to_vec();
        for ((column, preset), thumbnail) in (0..).zip(WallpaperPreset::ALL).zip(&thumbnails) {
            let tile = Rect::new_clamped(
                left + INSET + column * (tile_width + TILE_GAP),
                y + INSET,
                tile_width,
                tile_height,
            );
            let chosen = self.style.wallpaper == Wallpaper::Preset(preset);
            wallpaper_tile(ui, tile, preset, thumbnail, chosen);
        }
        let y = y + tiles;
        ui.divider(left + INSET, y, width - 2 * INSET);
        let custom = matches!(self.style.wallpaper, Wallpaper::Image(_));
        let toggle = if self.picker_open {
            "Hide"
        } else {
            "Choose..."
        };
        let size = (ui.button_width(toggle), CONTROL_HEIGHT);
        let control = row(
            ui,
            (left, y),
            width,
            "Custom image",
            Some("A WebP image from your Files folder"),
            size,
        );
        if custom {
            let badge = ui.text_width("In use", BADGE) + 16;
            ui.pill(
                "In use",
                (control.x() - badge - 10, control.y() + CONTROL_HEIGHT / 2),
                palette.accent,
            );
        }
        ui.button(control, toggle, Action::TogglePicker);
        if self.picker_open {
            self.image_picker(ui, left, y + TALL_ROW, width, custom);
        }
        card.bottom()
    }

    /// The images in the files folder, one row each, from `y`.
    fn image_picker(&self, ui: &mut Ui<'_, Action>, left: i32, y: i32, width: i32, custom: bool) {
        let palette = ui.palette;
        if self.images.is_empty() {
            let note = format!("No .webp images in {} yet", self.info.files_dir.display());
            ui.label_centered(
                &note,
                (left + INSET, y + 17),
                CAPTION,
                palette.text_muted,
                width - 2 * INSET,
            );
        }
        for ((index, path), top) in self.images.iter().enumerate().zip((y..).step_by(36)) {
            let rect = Rect::new_clamped(left + 8, top, width - 16, 34);
            let hovered = ui.hit(rect, Action::Image(index));
            let chosen = custom && self.picked.as_ref() == Some(path);
            if chosen || hovered {
                ui.fill(rect, CONTROL_RADIUS, palette.hover);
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
        let y = heading(ui, "Taskbar", left, y + SECTION_GAP, width);
        ui.card(Rect::new_clamped(left, y, width, 2 * ROW + TALL_ROW));
        let positions = [
            TaskbarPosition::Bottom,
            TaskbarPosition::Top,
            TaskbarPosition::Hidden,
        ];
        let options = ["Bottom", "Top", "Hidden"];
        let size = (ui.segmented_width(&options), CONTROL_HEIGHT);
        let control = row(ui, (left, y), width, "Position", None, size);
        let selected = positions
            .iter()
            .position(|&position| position == style.taskbar)
            .unwrap_or(0);
        ui.segmented(control, &options, selected, |index| {
            Action::Taskbar(positions.get(index).copied().unwrap_or_default())
        });
        let y = y + ROW;
        ui.divider(left + INSET, y, width - 2 * INSET);
        let control = row(ui, (left, y), width, "Show clock", None, TOGGLE_SIZE);
        let position = self.toggle_position(Action::Clock, style.clock);
        ui.toggle((control.x(), control.y()), position, Action::Clock);
        let y = y + ROW;
        ui.divider(left + INSET, y, width - 2 * INSET);
        let control = row(
            ui,
            (left, y),
            width,
            "Show mode indicator",
            Some("Whether the agent or a person is driving"),
            TOGGLE_SIZE,
        );
        let position = self.toggle_position(Action::ModeIndicator, style.mode_indicator);
        ui.toggle((control.x(), control.y()), position, Action::ModeIndicator);
        let y = y + TALL_ROW;

        let y = heading(ui, "Windows", left, y + SECTION_GAP, width);
        ui.card(Rect::new_clamped(left, y, width, 2 * ROW));
        let sides = [WindowControlsPosition::Right, WindowControlsPosition::Left];
        let options = ["Right", "Left"];
        let size = (ui.segmented_width(&options), CONTROL_HEIGHT);
        let control = row(ui, (left, y), width, "Window buttons", None, size);
        let selected = usize::from(style.window_controls == WindowControlsPosition::Left);
        ui.segmented(control, &options, selected, |index| {
            Action::Controls(sides.get(index).copied().unwrap_or_default())
        });
        let y = y + ROW;
        ui.divider(left + INSET, y, width - 2 * INSET);
        let names = RADII.map(|(name, _)| name);
        let size = (ui.segmented_width(&names), CONTROL_HEIGHT);
        let control = row(ui, (left, y), width, "Corner radius", None, size);
        let selected = RADII
            .iter()
            .position(|&(_, radius)| radius == style.radius)
            .unwrap_or(usize::MAX);
        ui.segmented(control, &names, selected, |index| {
            Action::Radius(RADII.get(index).map_or(0, |&(_, radius)| radius))
        });
        y + ROW
    }

    fn display(&self, ui: &mut Ui<'_, Action>, left: i32, y: i32, width: i32) -> i32 {
        let viewport = self.info.viewport;
        let scale = if viewport.dpr.fract() == 0.0 {
            format!("{}x", viewport.dpr)
        } else {
            format!("{:.2}x", viewport.dpr)
        };
        let xwayland = if self.info.xwayland_active {
            "Active"
        } else {
            "On demand"
        };
        let rows = [
            (
                "Resolution",
                format!("{} \u{d7} {}", viewport.width, viewport.height),
            ),
            ("Scale", scale),
            ("Graphics", "Wayland software compositor".to_owned()),
            ("XWayland", xwayland.to_owned()),
        ];
        let y = heading(ui, "Screen", left, y + SECTION_GAP, width);
        let y = info_card(ui, left, y, width, &rows);
        let palette = ui.palette;
        ui.label_centered(
            "The display adapts to the viewer's window automatically.",
            (left + 2, y + 18),
            CAPTION,
            palette.text_muted,
            width,
        );
        y + 26
    }

    fn about(&self, ui: &mut Ui<'_, Action>, left: i32, y: i32, width: i32) -> i32 {
        let palette = ui.palette;
        let y = y + SECTION_GAP;
        let hero = Rect::new_clamped(left, y, width, 80);
        ui.card(hero);
        let mark = Rect::new_clamped(left + INSET, y + 16, 48, 48);
        draw::hotseat_mark(
            ui.pixmap(),
            mark,
            12.0,
            palette.accent,
            Transform::identity(),
        );
        let text_x = mark.right() + 16;
        let room = hero.right() - INSET - text_x;
        let name_y = y + 31;
        let name_width = ui.label_centered("Hotseat", (text_x, name_y), HERO, palette.text, room);
        let version = format!("v{}", self.info.version);
        ui.pill(&version, (text_x + name_width + 8, name_y), palette.accent);
        ui.label_centered(
            "The desktop runtime for AI agents",
            (text_x, y + 53),
            CAPTION,
            palette.text_muted,
            room,
        );
        let rows = [
            ("Version", self.info.version.clone()),
            ("Architecture", std::env::consts::ARCH.to_owned()),
            ("User", self.user.clone()),
            ("Files folder", self.info.files_dir.display().to_string()),
            ("Installed apps", self.info.apps_count.to_string()),
        ];
        let y = heading(ui, "System", left, hero.bottom() + SECTION_GAP, width);
        info_card(ui, left, y, width, &rows)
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
) {
    let palette = ui.palette;
    let hit = Rect::new_clamped(tile.x(), tile.y(), tile.width(), tile.height() + 30);
    let hovered = ui.hit(hit, Action::Wallpaper(preset));
    let identity = Transform::identity();
    draw::image_rounded(
        ui.pixmap(),
        thumbnail,
        (tile.x(), tile.y()),
        tile,
        [8.0; 4],
        identity,
    );
    ui.outline(tile, 8.0, ColorU8::from_rgba(0, 0, 0, 20));
    let ring = match (chosen, hovered) {
        (true, _) => Some(palette.accent),
        (false, true) => Some(draw::with_alpha(palette.text, 38)),
        (false, false) => None,
    };
    if let Some(ring) = ring {
        draw::stroke_rounded(ui.pixmap(), tile.outset(4), [11.0; 4], 2.0, ring, identity);
    }
    if chosen {
        let center = (to_f32(tile.right() - 14), to_f32(tile.y() + 14));
        draw::fill_circle(ui.pixmap(), center, 8.0, palette.accent, identity);
        ui.check(center, 9.0, palette.on_accent);
    }
    let name = preset_name(preset);
    let name_width = ui.text_width(name, CAPTION).min(tile.width());
    ui.label_centered(
        name,
        (
            tile.x() + (tile.width() - name_width) / 2,
            tile.bottom() + 18,
        ),
        CAPTION,
        palette.text,
        tile.width(),
    );
}

/// The accent color row from `y`: the `active` accent's name, and the
/// swatches at the right; returns where it ends.
fn accents(ui: &mut Ui<'_, Action>, left: i32, y: i32, width: i32, active: Option<usize>) -> i32 {
    let name = active
        .and_then(|index| ACCENTS.get(index))
        .map_or("Custom", |(name, _)| *name);
    let count = i32::try_from(ACCENTS.len()).unwrap_or(0);
    let pitch = 2 * SWATCH_RADIUS + 8;
    let size = (count * pitch, 2 * SWATCH_RADIUS);
    let control = row(ui, (left, y), width, "Accent color", Some(name), size);
    for ((index, (_, color)), column) in ACCENTS.iter().enumerate().zip(0..) {
        let color = accent_color(*color);
        let center = (
            control.x() + 4 + SWATCH_RADIUS + column * pitch,
            control.y() + SWATCH_RADIUS,
        );
        let chosen = active == Some(index);
        ui.swatch(center, SWATCH_RADIUS, color, chosen, Action::Accent(index));
    }
    y + TALL_ROW
}

fn preset_name(preset: WallpaperPreset) -> &'static str {
    match preset {
        WallpaperPreset::Mist => "Mist",
        WallpaperPreset::Mesh => "Mesh",
        WallpaperPreset::Dunes => "Dunes",
        WallpaperPreset::Arcs => "Arcs",
    }
}

/// A section heading from `y`; returns where its card starts, 8 pixels
/// under the heading's baseline.
fn heading(ui: &mut Ui<'_, Action>, text: &str, left: i32, y: i32, width: i32) -> i32 {
    ui.heading(text, (left + 2, y + 5), width);
    y + 18
}

/// A card row from `at`, [`ROW`] tall with only a title or [`TALL_ROW`]
/// with a description under it; returns where its control of `size`
/// goes, on the right, vertically centered.
fn row(
    ui: &mut Ui<'_, Action>,
    at: (i32, i32),
    width: i32,
    title: &str,
    description: Option<&str>,
    size: (i32, i32),
) -> Rect {
    let palette = ui.palette;
    let (left, y) = at;
    let height = if description.is_some() { TALL_ROW } else { ROW };
    let control_width = size.0.min(width - 2 * INSET);
    let control = Rect::new_clamped(
        left + width - INSET - control_width,
        y + (height - size.1) / 2,
        control_width,
        size.1,
    );
    let room = control.x() - left - 2 * INSET;
    match description {
        Some(description) => {
            ui.label_centered(title, (left + INSET, y + 21), BODY, palette.text, room);
            ui.label_centered(
                description,
                (left + INSET, y + 39),
                CAPTION,
                palette.text_muted,
                room,
            );
        }
        None => {
            ui.label_centered(
                title,
                (left + INSET, y + height / 2),
                BODY,
                palette.text,
                room,
            );
        }
    }
    control
}

/// A card of read-only rows from `y`; returns where it ends.
fn info_card(
    ui: &mut Ui<'_, Action>,
    left: i32,
    y: i32,
    width: i32,
    rows: &[(&str, String)],
) -> i32 {
    let palette = ui.palette;
    let height = i32::try_from(rows.len()).unwrap_or(0) * INFO_ROW;
    ui.card(Rect::new_clamped(left, y, width, height));
    let value_style = BODY.tabular();
    for (index, (label, value)) in (0..).zip(rows) {
        let top = y + index * INFO_ROW;
        if index > 0 {
            ui.divider(left + INSET, top, width - 2 * INSET);
        }
        let center_y = top + INFO_ROW / 2;
        let half = (width - 2 * INSET) / 2;
        ui.label_centered(
            label,
            (left + INSET, center_y),
            BODY,
            palette.text_muted,
            half,
        );
        let value_width = ui
            .text_width(value, value_style)
            .min(width - 2 * INSET - half);
        ui.label_centered(
            value,
            (left + width - INSET - value_width, center_y),
            value_style,
            palette.text,
            value_width,
        );
    }
    y + height
}

/// The sidebar's 16 pixel icon for `section`, centered at `center`, in
/// 1.5 pixel strokes.
fn icon(pixmap: &mut Pixmap, section: Section, center: (i32, i32), color: ColorU8) {
    let (x, y) = (to_f32(center.0), to_f32(center.1));
    let identity = Transform::identity();
    match section {
        Section::Appearance => {
            draw::stroke_circle(pixmap, (x, y), 7.0, 1.5, color, identity);
            // The left half filled: light and dark.
            let mut half = PathBuilder::new();
            half.move_to(x, y - 7.0);
            half.cubic_to(x - 3.9, y - 7.0, x - 7.0, y - 3.9, x - 7.0, y);
            half.cubic_to(x - 7.0, y + 3.9, x - 3.9, y + 7.0, x, y + 7.0);
            half.close();
            if let Some(path) = half.finish() {
                draw::fill_path(pixmap, &path, color, identity);
            }
        }
        Section::Desktop => {
            let screen = Rect::new_clamped(center.0 - 8, center.1 - 6, 16, 12);
            draw::stroke_rounded(pixmap, screen, [2.5; 4], 1.5, color, identity);
            draw::fill_rect(
                pixmap,
                Rect::new_clamped(center.0 - 8, center.1 + 2, 16, 4),
                color,
                identity,
            );
        }
        Section::Display => {
            let screen = Rect::new_clamped(center.0 - 8, center.1 - 7, 16, 11);
            draw::stroke_rounded(pixmap, screen, [2.0; 4], 1.5, color, identity);
            draw::line(pixmap, [(x, y + 4.0), (x, y + 7.0)], 1.5, color, identity);
            draw::line(
                pixmap,
                [(x - 4.0, y + 7.25), (x + 4.0, y + 7.25)],
                1.5,
                color,
                identity,
            );
        }
        Section::About => {
            draw::stroke_circle(pixmap, (x, y), 7.0, 1.5, color, identity);
            draw::fill_circle(pixmap, (x, y - 3.5), 1.1, color, identity);
            draw::line(pixmap, [(x, y - 1.0), (x, y + 4.0)], 1.6, color, identity);
        }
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
            viewport: Viewport::default(),
            xwayland_active: false,
            files_dir: PathBuf::from("/home/seat/files"),
            apps_count: 3,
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

    /// Clicks the first target for `action`, scrolling down to it from
    /// the top as a person would.
    fn click(view: &mut SettingsView, action: Action) {
        view.scroll = 0;
        let rect = loop {
            draw(view);
            if let Some(&(rect, _)) = view.hits.iter().find(|(_, hit)| *hit == action) {
                break rect;
            }
            assert!(view.on_scroll(0, 0, 120.0), "{action:?} is never on screen");
        };
        let (x, y) = (rect.x() + rect.width() / 2, rect.y() + rect.height() / 2);
        view.on_pointer(PointerEvent::Motion { x, y });
        assert!(view.on_pointer(PointerEvent::Press { x, y }));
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
        click(&mut view, Action::Radius(16));
        click(&mut view, Action::Controls(WindowControlsPosition::Left));
        assert_eq!(view.style.taskbar, TaskbarPosition::Top);
        assert!(!view.style.clock);
        assert_eq!(view.style.radius, 16);
        assert_eq!(view.style.window_controls, WindowControlsPosition::Left);
    }

    #[test]
    fn a_picked_image_that_is_not_webp_is_refused_with_a_notice() {
        let files = std::env::temp_dir().join(format!("hotseat-picker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&files);
        std::fs::create_dir_all(&files).expect("files");
        let mut view = SettingsView::new(
            ShellInfo {
                files_dir: files.clone(),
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
        assert!(view.on_scroll(0, 0, 10_000.0), "scrolled to the end");
        draw_at(&mut view, (780, 360));
        let (x, y) = view
            .hits
            .iter()
            .find(|(_, hit)| *hit == Action::TogglePicker)
            .map(|(rect, _)| (rect.x() + 1, rect.y() + 1))
            .expect("the picker's button is on screen");
        view.on_pointer(PointerEvent::Press { x, y });
        assert!(!view.picker_open);
        let scroll = view.scroll;
        draw_at(&mut view, (780, 360));
        assert_eq!(
            scroll,
            view.content_height - 360,
            "at once at the shorter page's end"
        );
        std::fs::remove_dir_all(&files).expect("cleans up");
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
            assert!(!view.on_scroll(0, 0, 120.0), "{section:?} fits the window");
        }
        view.show(Section::Appearance);
        draw_at(&mut view, (780, 360));
        assert!(view.on_scroll(0, 0, 10_000.0), "a short window scrolls");
        assert_eq!(view.scroll, view.content_height - 360);
        assert!(!view.on_scroll(0, 0, 10.0), "at the end");
    }
}
