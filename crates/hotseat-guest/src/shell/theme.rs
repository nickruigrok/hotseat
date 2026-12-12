//! Resolves a Seat's [`Theme`] into the concrete style the shell draws with.

use hotseat_proto::{
    ColorScheme, HexColor, TaskbarPosition, Theme, ThemeConfig, ThemePalette, Wallpaper,
    WindowChrome, WindowControlsPosition,
};
use serde::{Deserialize, Serialize};
use tiny_skia::ColorU8;

use crate::ui::draw::{mix, rgb, with_alpha};
use crate::ui::tokens::WINDOW_RADIUS;

/// The colors the shell draws with, all opaque unless noted. Surfaces come
/// in three levels: the base (`surface`), the content sheet on it
/// (`sheet`) and cards on that (`card`). Borders, hover and pressed are
/// translucent, so they read the same on glass and on every surface.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Palette {
    /// Whether these are the dark scheme's colors.
    pub dark: bool,
    /// Brand accent: launcher, active pill, focus, snap preview.
    pub accent: ColorU8,
    /// Text and glyphs drawn on the accent.
    pub on_accent: ColorU8,
    /// The base surface: what a built-in app's sidebar shows on its own,
    /// and windows' glass where there is no wallpaper to frost.
    pub surface: ColorU8,
    /// The taskbar's frosted glass tint over the blurred wallpaper
    /// (translucent): the host's surface when it sets one.
    pub glass: ColorU8,
    /// The popups' glass tint over the blurred screen behind them
    /// (translucent): the host's surface when it sets one.
    pub popup_glass: ColorU8,
    /// A window's glass tint, under its titlebar and an app's sidebar
    /// (translucent): the host's surface when it sets one.
    pub mica: ColorU8,
    /// A content sheet on the base surface.
    pub sheet: ColorU8,
    /// Cards on a sheet, and raised controls.
    pub card: ColorU8,
    /// A window's client area before its app draws.
    pub window: ColorU8,
    /// Hairline borders (translucent).
    pub border: ColorU8,
    /// The host's border, when it sets one: frames and the taskbar edge
    /// draw their outer hairline in it instead of their own shade.
    pub host_border: Option<ColorU8>,
    /// Primary text.
    pub text: ColorU8,
    /// Text of unfocused windows and secondary labels.
    pub text_muted: ColorU8,
    /// Hovered buttons and pills (translucent).
    pub hover: ColorU8,
    /// Pressed buttons (translucent).
    pub pressed: ColorU8,
    /// The hovered close button.
    pub close: ColorU8,
}

impl Palette {
    /// These colors with `accent` as the accent, and text on it to match.
    #[must_use]
    pub fn with_accent(self, accent: ColorU8) -> Self {
        Self {
            accent,
            on_accent: readable_on(accent),
            ..self
        }
    }
}

/// Which appearance and desktop settings the host locked for the active color
/// scheme: set when the host's [`ThemeConfig`] has `locked: true` and
/// explicitly configured that setting.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag mirrors one lockable ThemeConfig setting"
)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LockedTheme {
    pub mode: bool,
    pub accent: bool,
    pub wallpaper: bool,
    pub reduced_motion: bool,
    pub taskbar: bool,
    pub clock: bool,
    pub window_controls: bool,
}

impl LockedTheme {
    /// Derives the locked UI controls from the host's `theme` while
    /// `active_scheme` is shown.
    #[must_use]
    pub fn from_host(theme: &Theme, active_scheme: ColorScheme) -> Self {
        let Theme::Config(config) = theme else {
            return Self::default();
        };
        if config.locked != Some(true) {
            return Self::default();
        }
        let palette = match active_scheme {
            ColorScheme::Light => config.light.as_ref(),
            ColorScheme::Dark => config.dark.as_ref(),
        };
        Self {
            mode: config.mode.is_some(),
            accent: config.accent.is_some() || palette.is_some_and(|p| p.accent.is_some()),
            wallpaper: palette.is_some_and(|p| p.wallpaper.is_some()),
            reduced_motion: config.reduced_motion.is_some(),
            taskbar: config.taskbar.is_some(),
            clock: config.clock.is_some(),
            window_controls: config.window_controls.is_some(),
        }
    }
}

/// Everything the shell needs to lay out and draw itself.
#[derive(Debug, Clone, PartialEq)]
pub struct ShellStyle {
    /// Light or dark.
    pub scheme: ColorScheme,
    /// Floating windows, or one full-bleed app.
    pub chrome: WindowChrome,
    /// Where the taskbar sits.
    pub taskbar: TaskbarPosition,
    /// Where the window controls sit.
    pub window_controls: WindowControlsPosition,
    /// Whether the taskbar shows the clock.
    pub clock: bool,
    /// Whether desktop and app animations are turned off.
    pub reduced_motion: bool,
    /// Corner radius of floating windows, in pixels.
    pub radius: u8,
    /// The desktop's wallpaper.
    pub wallpaper: Wallpaper,
    /// A font file path or name for labels, if the theme sets one.
    pub font: Option<String>,
    /// The colors.
    pub palette: Palette,
}

impl Default for ShellStyle {
    fn default() -> Self {
        Self::resolve(&Theme::default())
    }
}

impl ShellStyle {
    /// Resolves `theme`: the scheme's palette overrides first, then the
    /// shared accent, then Hotseat's neutral defaults.
    #[must_use]
    pub fn resolve(theme: &Theme) -> Self {
        let defaults = ThemeConfig::default();
        let (config, scheme) = match theme {
            Theme::Mode(scheme) => (&defaults, *scheme),
            Theme::Config(config) => (config.as_ref(), config.mode.unwrap_or_default()),
        };
        let overrides = match scheme {
            ColorScheme::Light => config.light.as_ref(),
            ColorScheme::Dark => config.dark.as_ref(),
        };
        let base = base_palette(scheme);
        let accent = overrides
            .and_then(|palette| palette.accent.as_ref())
            .or(config.accent.as_ref())
            .and_then(parse_hex)
            .unwrap_or(base.accent);
        let host = |field: fn(&ThemePalette) -> Option<&HexColor>| {
            overrides.and_then(field).and_then(parse_hex)
        };
        let host_surface = host(|palette| palette.surface.as_ref());
        let host_border = host(|palette| palette.border.as_ref());
        let surface = host_surface.unwrap_or(base.surface);
        // Glass takes the host's surface at the glass's own translucency.
        let tint = |glass: ColorU8| {
            host_surface.map_or(glass, |surface| with_alpha(surface, glass.alpha()))
        };
        let text = host(|palette| palette.text.as_ref()).unwrap_or(base.text);
        let (sheet, card) = host_surface.map_or((base.sheet, base.card), raised);
        let palette = Palette {
            dark: scheme == ColorScheme::Dark,
            accent,
            on_accent: readable_on(accent),
            surface,
            glass: tint(base.glass),
            popup_glass: tint(base.popup_glass),
            mica: tint(base.mica),
            sheet,
            card,
            border: host_border.unwrap_or(base.border),
            host_border,
            text,
            text_muted: mix(text, surface, 0.45),
            hover: base.hover,
            pressed: base.pressed,
            // On the host's surface a window opens as a sheet, as in dark.
            window: if host_surface.is_some() {
                sheet
            } else {
                base.window
            },
            close: rgb(0xE5, 0x48, 0x4D),
        };
        Self {
            scheme,
            chrome: config.chrome.unwrap_or_default(),
            taskbar: config.taskbar.unwrap_or_default(),
            window_controls: config.window_controls.unwrap_or_default(),
            clock: config.clock.unwrap_or(true),
            reduced_motion: config.reduced_motion.unwrap_or(false),
            radius: config
                .radius
                .map_or_else(|| u8::try_from(WINDOW_RADIUS).unwrap_or(u8::MAX), u8::from),
            wallpaper: overrides
                .and_then(|palette| palette.wallpaper.clone())
                .unwrap_or_default(),
            font: config.font.clone(),
            palette,
        }
    }
}

struct Base {
    accent: ColorU8,
    surface: ColorU8,
    glass: ColorU8,
    popup_glass: ColorU8,
    mica: ColorU8,
    sheet: ColorU8,
    card: ColorU8,
    window: ColorU8,
    border: ColorU8,
    hover: ColorU8,
    pressed: ColorU8,
    text: ColorU8,
}

const fn base_palette(scheme: ColorScheme) -> Base {
    match scheme {
        ColorScheme::Light => Base {
            accent: rgb(0x25, 0x63, 0xEB),
            surface: rgb(0xEE, 0xF0, 0xF3),
            glass: ColorU8::from_rgba(248, 251, 255, 120),
            popup_glass: ColorU8::from_rgba(250, 252, 255, 162),
            mica: ColorU8::from_rgba(246, 249, 254, 194),
            sheet: rgb(0xF9, 0xF9, 0xFB),
            card: rgb(0xFF, 0xFF, 0xFF),
            window: rgb(0xFF, 0xFF, 0xFF),
            border: ColorU8::from_rgba(0, 0, 0, 20),
            hover: ColorU8::from_rgba(0, 0, 0, 13),
            pressed: ColorU8::from_rgba(0, 0, 0, 23),
            text: rgb(0x18, 0x18, 0x1B),
        },
        ColorScheme::Dark => Base {
            accent: rgb(0x60, 0xA5, 0xFA),
            surface: rgb(0x1C, 0x1C, 0x20),
            glass: ColorU8::from_rgba(18, 22, 32, 130),
            popup_glass: ColorU8::from_rgba(22, 26, 36, 172),
            mica: ColorU8::from_rgba(22, 26, 35, 206),
            sheet: rgb(0x23, 0x23, 0x27),
            card: rgb(0x2C, 0x2C, 0x31),
            window: rgb(0x23, 0x23, 0x27),
            border: ColorU8::from_rgba(255, 255, 255, 20),
            hover: ColorU8::from_rgba(255, 255, 255, 15),
            pressed: ColorU8::from_rgba(255, 255, 255, 26),
            text: rgb(0xF4, 0xF4, 0xF5),
        },
    }
}

/// `#RRGGBB` to a color; the type already validated the format.
fn parse_hex(color: &HexColor) -> Option<ColorU8> {
    let hex = color.as_str().strip_prefix('#')?;
    let channel = |at: usize| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok();
    Some(rgb(channel(0)?, channel(2)?, channel(4)?))
}

/// Whether dark text reads better than white on `background`.
fn is_light(background: ColorU8) -> bool {
    // Rec. 709 luma, in 0..=255.
    let luma = 0.2126 * f32::from(background.red())
        + 0.7152 * f32::from(background.green())
        + 0.0722 * f32::from(background.blue());
    luma > 160.0
}

/// White or near-black, whichever reads better on `background`.
fn readable_on(background: ColorU8) -> ColorU8 {
    if is_light(background) {
        rgb(0x11, 0x11, 0x13)
    } else {
        rgb(0xFF, 0xFF, 0xFF)
    }
}

/// The sheet and card a step up from a host's `surface`, as the defaults
/// step up from theirs: towards white, gently on a dark surface so its
/// light text still reads.
fn raised(surface: ColorU8) -> (ColorU8, ColorU8) {
    const WHITE: ColorU8 = rgb(0xFF, 0xFF, 0xFF);
    if is_light(surface) {
        (mix(surface, WHITE, 0.65), WHITE)
    } else {
        (mix(surface, WHITE, 0.03), mix(surface, WHITE, 0.07))
    }
}

#[cfg(test)]
mod tests {
    use hotseat_proto::{CornerRadius, WallpaperPreset};

    use super::*;

    fn hex(value: &str) -> HexColor {
        value.parse().expect("valid color")
    }

    #[test]
    fn shorthand_uses_the_neutral_defaults() {
        let light = ShellStyle::resolve(&Theme::Mode(ColorScheme::Light));
        let dark = ShellStyle::resolve(&Theme::Mode(ColorScheme::Dark));
        assert_eq!(light.chrome, WindowChrome::Windowed);
        assert_eq!(light.taskbar, TaskbarPosition::Bottom);
        assert_eq!(i32::from(light.radius), WINDOW_RADIUS);
        assert_eq!(light.wallpaper, Wallpaper::default());
        assert_ne!(light.palette.surface, dark.palette.surface);
        assert_ne!(light.palette.text, dark.palette.text);
        assert!(!light.palette.dark && dark.palette.dark);
        // Three surface levels, from the base up.
        for palette in [light.palette, dark.palette] {
            assert_ne!(palette.surface, palette.sheet);
            assert_ne!(palette.sheet, palette.card);
            assert!(palette.border.alpha() < 255 && palette.hover.alpha() < 255);
        }
    }

    #[test]
    fn scheme_overrides_beat_the_shared_accent() {
        let theme = Theme::Config(Box::new(ThemeConfig {
            mode: Some(ColorScheme::Dark),
            accent: Some(hex("#112233")),
            dark: Some(ThemePalette {
                accent: Some(hex("#635BFF")),
                wallpaper: Some(Wallpaper::Preset(WallpaperPreset::Arcs)),
                ..ThemePalette::default()
            }),
            light: Some(ThemePalette {
                wallpaper: Some(Wallpaper::Preset(WallpaperPreset::Dunes)),
                ..ThemePalette::default()
            }),
            chrome: Some(WindowChrome::Borderless),
            taskbar: Some(TaskbarPosition::Top),
            window_controls: Some(WindowControlsPosition::Left),
            radius: Some(CornerRadius::try_from(0).expect("valid radius")),
            clock: Some(false),
            reduced_motion: Some(true),
            ..ThemeConfig::default()
        }));
        let style = ShellStyle::resolve(&theme);
        assert_eq!(style.palette.accent, rgb(0x63, 0x5B, 0xFF));
        assert_eq!(style.wallpaper, Wallpaper::Preset(WallpaperPreset::Arcs));
        assert_eq!(style.chrome, WindowChrome::Borderless);
        assert_eq!(style.taskbar, TaskbarPosition::Top);
        assert_eq!(style.window_controls, WindowControlsPosition::Left);
        assert_eq!(style.radius, 0);
        assert!(!style.clock);
        assert!(style.reduced_motion);

        let mut light = theme;
        light.apply_update(Theme::Mode(ColorScheme::Light));
        let style = ShellStyle::resolve(&light);
        assert_eq!(style.palette.accent, rgb(0x11, 0x22, 0x33));
        assert_eq!(style.wallpaper, Wallpaper::Preset(WallpaperPreset::Dunes));
        assert_eq!(style.chrome, WindowChrome::Borderless);
        assert!(style.reduced_motion);
    }

    #[test]
    fn a_host_surface_raises_its_own_sheet_and_card() {
        let theme = Theme::Config(Box::new(ThemeConfig {
            light: Some(ThemePalette {
                surface: Some(hex("#111111")),
                text: Some(hex("#FFFFFF")),
                ..ThemePalette::default()
            }),
            ..ThemeConfig::default()
        }));
        let palette = ShellStyle::resolve(&theme).palette;
        for level in [palette.surface, palette.sheet, palette.card, palette.window] {
            assert!(!is_light(level), "{level:?} is dark under white text");
        }
        assert_ne!(palette.surface, palette.sheet);
        assert_ne!(palette.sheet, palette.card);
        assert_eq!(palette.window, palette.sheet);
    }

    #[test]
    fn locked_theme_marks_only_explicit_host_fields_for_active_scheme() {
        let unlocked = Theme::Config(Box::new(ThemeConfig {
            mode: Some(ColorScheme::Dark),
            reduced_motion: Some(true),
            ..ThemeConfig::default()
        }));
        assert_eq!(
            LockedTheme::from_host(&unlocked, ColorScheme::Dark),
            LockedTheme::default()
        );

        let locked = Theme::Config(Box::new(ThemeConfig {
            locked: Some(true),
            reduced_motion: Some(true),
            light: Some(ThemePalette {
                wallpaper: Some(Wallpaper::Preset(WallpaperPreset::Dunes)),
                ..ThemePalette::default()
            }),
            dark: Some(ThemePalette {
                accent: Some(hex("#635BFF")),
                ..ThemePalette::default()
            }),
            ..ThemeConfig::default()
        }));
        assert_eq!(
            LockedTheme::from_host(&locked, ColorScheme::Light),
            LockedTheme {
                wallpaper: true,
                reduced_motion: true,
                ..LockedTheme::default()
            }
        );
        assert_eq!(
            LockedTheme::from_host(&locked, ColorScheme::Dark),
            LockedTheme {
                accent: true,
                reduced_motion: true,
                ..LockedTheme::default()
            }
        );
    }
}
