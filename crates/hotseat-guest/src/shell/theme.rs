//! Resolves a Seat's [`Theme`] into the concrete style the shell draws with.

use hotseat_proto::{
    ColorScheme, HexColor, SeatMode, TaskbarPosition, Theme, ThemeConfig, ThemePalette, Wallpaper,
    WindowChrome, WindowControlsPosition,
};
use tiny_skia::ColorU8;

use crate::ui::draw::{mix, rgb};

/// Window corner radius when the theme sets none.
const DEFAULT_RADIUS: u8 = 12;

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
    /// The base surface: titlebars and sidebars.
    pub surface: ColorU8,
    /// A content sheet on the base surface.
    pub sheet: ColorU8,
    /// Cards on a sheet, and raised controls.
    pub card: ColorU8,
    /// A window's client area before its app draws.
    pub window: ColorU8,
    /// Hairline borders (translucent).
    pub border: ColorU8,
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
    /// The taskbar dot for `mode`: blue while the agent drives, amber
    /// while a person does, neutral while nobody does.
    #[must_use]
    pub const fn mode_color(&self, mode: SeatMode) -> ColorU8 {
        match mode {
            SeatMode::Agent => rgb(0x3B, 0x82, 0xF6),
            SeatMode::Human => rgb(0xF5, 0x9E, 0x0B),
            SeatMode::Observe => self.text_muted,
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
    /// Whether the taskbar shows the mode dot.
    pub mode_indicator: bool,
    /// Whether the taskbar shows the clock.
    pub clock: bool,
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
        let pick = |field: fn(&ThemePalette) -> Option<&HexColor>, default: ColorU8| {
            overrides
                .and_then(field)
                .and_then(parse_hex)
                .unwrap_or(default)
        };
        let accent = overrides
            .and_then(|palette| palette.accent.as_ref())
            .or(config.accent.as_ref())
            .and_then(parse_hex)
            .unwrap_or(base.accent);
        let surface = pick(|palette| palette.surface.as_ref(), base.surface);
        let text = pick(|palette| palette.text.as_ref(), base.text);
        let palette = Palette {
            dark: scheme == ColorScheme::Dark,
            accent,
            on_accent: readable_on(accent),
            surface,
            sheet: base.sheet,
            card: base.card,
            border: pick(|palette| palette.border.as_ref(), base.border),
            text,
            text_muted: mix(text, surface, 0.45),
            hover: base.hover,
            pressed: base.pressed,
            window: base.window,
            close: rgb(0xC4, 0x2B, 0x1C),
        };
        Self {
            scheme,
            chrome: config.chrome.unwrap_or_default(),
            taskbar: config.taskbar.unwrap_or_default(),
            window_controls: config.window_controls.unwrap_or_default(),
            mode_indicator: config.mode_indicator.unwrap_or(true),
            clock: config.clock.unwrap_or(true),
            radius: config.radius.map_or(DEFAULT_RADIUS, u8::from),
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

/// White or near-black, whichever reads better on `background`.
fn readable_on(background: ColorU8) -> ColorU8 {
    // Rec. 709 luma, in 0..=255.
    let luma = 0.2126 * f32::from(background.red())
        + 0.7152 * f32::from(background.green())
        + 0.0722 * f32::from(background.blue());
    if luma > 160.0 {
        rgb(0x11, 0x11, 0x13)
    } else {
        rgb(0xFF, 0xFF, 0xFF)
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
        assert_eq!(light.radius, DEFAULT_RADIUS);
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
        assert!(style.mode_indicator);

        let mut light = theme;
        light.apply_update(Theme::Mode(ColorScheme::Light));
        let style = ShellStyle::resolve(&light);
        assert_eq!(style.palette.accent, rgb(0x11, 0x22, 0x33));
        assert_eq!(style.wallpaper, Wallpaper::Preset(WallpaperPreset::Dunes));
        assert_eq!(style.chrome, WindowChrome::Borderless);
    }
}
