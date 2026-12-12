//! JSON types of the host's HTTP, event and MCP APIs.
//!
//! Fields are `camelCase` and enum values `snake_case` on the wire, so the
//! TypeScript SDK reads them without renaming.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The longest [`SeatId`], in bytes.
pub const SEAT_ID_MAX_LEN: usize = 64;

/// Maximum window corner radius in pixels.
pub const MAX_CORNER_RADIUS: u8 = 16;

/// A Seat's (or persistent profile's) stable id: 1 to [`SEAT_ID_MAX_LEN`]
/// characters of `a-z`, `0-9`, `-` or `_`, so it is safe in URLs, paths and
/// log lines as is.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SeatId(String);

/// A string that is not a valid [`SeatId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("a seat id is 1 to 64 characters of a-z, 0-9, '-' or '_'")]
pub struct InvalidSeatId;

impl SeatId {
    /// The id as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SeatId {
    type Error = InvalidSeatId;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let valid = !value.is_empty()
            && value.len() <= SEAT_ID_MAX_LEN
            && value
                .bytes()
                .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'));
        if valid {
            Ok(Self(value))
        } else {
            Err(InvalidSeatId)
        }
    }
}

impl FromStr for SeatId {
    type Err = InvalidSeatId;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::try_from(value.to_owned())
    }
}

impl From<SeatId> for String {
    fn from(id: SeatId) -> Self {
        id.0
    }
}

impl fmt::Display for SeatId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A validated `#RRGGBB` sRGB hex color string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct HexColor(String);

/// A string that is not a valid `#RRGGBB` hex color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("a color must be a 6-digit hex string such as #635BFF")]
pub struct InvalidHexColor;

impl HexColor {
    /// The hex color string (e.g. `"#635BFF"`).
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for HexColor {
    type Error = InvalidHexColor;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let bytes = value.as_bytes();
        let valid =
            bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(u8::is_ascii_hexdigit);
        if valid {
            Ok(Self(value))
        } else {
            Err(InvalidHexColor)
        }
    }
}

impl FromStr for HexColor {
    type Err = InvalidHexColor;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::try_from(value.to_owned())
    }
}

impl From<HexColor> for String {
    fn from(color: HexColor) -> Self {
        color.0
    }
}

impl fmt::Display for HexColor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The largest custom [`Wallpaper`] image, in bytes: a light and a dark
/// one, base64 in one theme, still fit the host API's 2 MiB request body.
pub const MAX_WALLPAPER_BYTES: usize = 512 * 1024;

/// The data URL prefixes of a custom [`Wallpaper`] image.
const WEBP_DATA_URL: &str = "data:image/webp;base64,";
const PNG_DATA_URL: &str = "data:image/png;base64,";
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// A built-in desktop wallpaper, drawn by the Seat at any size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WallpaperPreset {
    /// Soft gradient with sweeping horizon ribbons.
    #[default]
    Mist,
    /// Blurred color glows.
    Mesh,
    /// Layered waves.
    Dunes,
    /// Overlapping frosted circles.
    Arcs,
}

impl WallpaperPreset {
    /// Every preset, in the order a picker shows them.
    pub const ALL: [Self; 4] = [Self::Mist, Self::Mesh, Self::Dunes, Self::Arcs];

    /// Its wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mist => "mist",
            Self::Mesh => "mesh",
            Self::Dunes => "dunes",
            Self::Arcs => "arcs",
        }
    }
}

/// The desktop backdrop: a built-in preset (`"mist"`, `"mesh"`, `"dunes"`,
/// `"arcs"`), or a custom PNG or WebP image as a `data:image/png;base64,`
/// or `data:image/webp;base64,` URL of at most [`MAX_WALLPAPER_BYTES`]
/// and 4096×4096 pixels. The Seat draws a larger image as the default
/// preset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Wallpaper {
    /// A built-in wallpaper.
    Preset(WallpaperPreset),
    /// A custom image, drawn to cover the screen.
    Image(WallpaperImage),
}

impl Default for Wallpaper {
    fn default() -> Self {
        Self::Preset(WallpaperPreset::default())
    }
}

/// A custom wallpaper's PNG or WebP file: 1 to [`MAX_WALLPAPER_BYTES`]
/// bytes with a PNG or WebP header. Cloning and comparing a clone are
/// cheap.
#[derive(Clone, Eq)]
pub struct WallpaperImage(Arc<[u8]>);

impl PartialEq for WallpaperImage {
    fn eq(&self, other: &Self) -> bool {
        // A clone shares its bytes, so it compares without reading them.
        Arc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}

impl WallpaperImage {
    /// `bytes` as a wallpaper image.
    ///
    /// # Errors
    ///
    /// When it is empty, larger than [`MAX_WALLPAPER_BYTES`] or neither
    /// PNG nor WebP.
    pub fn new(bytes: Vec<u8>) -> Result<Self, InvalidWallpaper> {
        if (is_png(&bytes) || is_webp(&bytes)) && bytes.len() <= MAX_WALLPAPER_BYTES {
            Ok(Self(bytes.into()))
        } else {
            Err(InvalidWallpaper)
        }
    }

    /// The PNG or WebP file.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }

    /// Whether this image is PNG (otherwise WebP).
    #[must_use]
    pub fn is_png(&self) -> bool {
        is_png(&self.0)
    }
}

fn is_png(bytes: &[u8]) -> bool {
    bytes.starts_with(PNG_SIGNATURE)
}

fn is_webp(bytes: &[u8]) -> bool {
    bytes.get(..4) == Some(b"RIFF") && bytes.get(8..12) == Some(b"WEBP")
}

impl fmt::Debug for WallpaperImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WallpaperImage({} bytes)", self.0.len())
    }
}

/// A string that is not a valid [`Wallpaper`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error(
    "a wallpaper is \"mist\", \"mesh\", \"dunes\", \"arcs\" or a data:image/png;base64 or data:image/webp;base64 URL of at most 512 KiB"
)]
pub struct InvalidWallpaper;

impl TryFrom<String> for Wallpaper {
    type Error = InvalidWallpaper;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let image = value
            .strip_prefix(PNG_DATA_URL)
            .map(|encoded| (encoded, is_png as fn(&[u8]) -> bool))
            .or_else(|| {
                value
                    .strip_prefix(WEBP_DATA_URL)
                    .map(|encoded| (encoded, is_webp as fn(&[u8]) -> bool))
            });
        if let Some((encoded, matches)) = image {
            // Checked before decoding, so an oversized URL allocates nothing.
            if encoded.len() > MAX_WALLPAPER_BYTES.div_ceil(3) * 4 {
                return Err(InvalidWallpaper);
            }
            let bytes = STANDARD.decode(encoded).map_err(|_| InvalidWallpaper)?;
            if !matches(&bytes) {
                return Err(InvalidWallpaper);
            }
            return WallpaperImage::new(bytes).map(Self::Image);
        }
        WallpaperPreset::ALL
            .into_iter()
            .find(|preset| preset.as_str() == value)
            .map(Self::Preset)
            .ok_or(InvalidWallpaper)
    }
}

impl FromStr for Wallpaper {
    type Err = InvalidWallpaper;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::try_from(value.to_owned())
    }
}

impl From<Wallpaper> for String {
    fn from(wallpaper: Wallpaper) -> Self {
        match wallpaper {
            Wallpaper::Preset(preset) => preset.as_str().to_owned(),
            Wallpaper::Image(image) => {
                let prefix = if image.is_png() {
                    PNG_DATA_URL
                } else {
                    WEBP_DATA_URL
                };
                format!("{prefix}{}", STANDARD.encode(image.bytes()))
            }
        }
    }
}

/// Window corner radius in pixels (`0..=16`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct CornerRadius(u8);

/// A corner radius outside `0..=16`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("corner radius must be between 0 and {MAX_CORNER_RADIUS} pixels")]
pub struct InvalidCornerRadius;

impl CornerRadius {
    /// Radius in pixels.
    #[must_use]
    pub const fn pixels(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for CornerRadius {
    type Error = InvalidCornerRadius;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        if value <= MAX_CORNER_RADIUS {
            Ok(Self(value))
        } else {
            Err(InvalidCornerRadius)
        }
    }
}

impl From<CornerRadius> for u8 {
    fn from(radius: CornerRadius) -> Self {
        radius.0
    }
}

/// Who drives a Seat. The guest's arbiter enforces it atomically: in
/// `Human`, agent input is refused; in `Agent`, viewer input is ignored; in
/// `Observe`, both are.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SeatMode {
    /// The agent drives; viewers watch.
    #[default]
    Agent,
    /// A person drives; agent actions fail with `seat_in_human_mode`.
    Human,
    /// Nobody drives; the Seat is read-only.
    Observe,
}

/// Where a Seat is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SeatStatus {
    /// Booting or restoring from a snapshot.
    Starting,
    /// Desktop ready.
    Running,
    /// Hibernated to disk; holds no host memory.
    Paused,
    /// Destroyed, with its ephemeral disk.
    Stopped,
}

/// Light or dark color scheme. Also syncs Chromium's `prefers-color-scheme`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorScheme {
    /// Light neutral palette.
    #[default]
    Light,
    /// Dark neutral palette.
    Dark,
}

/// How windows and chrome appear on the Seat's desktop.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowChrome {
    /// Floating windows with titlebars and taskbar.
    #[default]
    Windowed,
    /// Single full-bleed app with no window borders, titlebar, or taskbar.
    Borderless,
}

/// Where the taskbar sits on the Seat's desktop.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskbarPosition {
    /// Along the bottom edge.
    #[default]
    Bottom,
    /// Along the top edge.
    Top,
    /// Hidden.
    Hidden,
}

/// Where minimize, maximize and close buttons sit on window titlebars.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowControlsPosition {
    /// Right side of the titlebar.
    #[default]
    Right,
    /// Left side of the titlebar.
    Left,
    /// Hidden.
    Hidden,
}

/// Color overrides applied for one [`ColorScheme`] (`light` or `dark`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct ThemePalette {
    /// Brand accent color (overrides `ThemeConfig::accent` for this scheme).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accent: Option<HexColor>,
    /// Desktop wallpaper: a built-in preset (`"mist"` when unset) or a
    /// custom WebP data URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wallpaper: Option<Wallpaper>,
    /// Titlebar and taskbar surface color.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub surface: Option<HexColor>,
    /// Hairline border color.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border: Option<HexColor>,
    /// Primary text color.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<HexColor>,
}

/// Full desktop theme and chrome configuration, switchable live.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct ThemeConfig {
    /// Active light or dark color scheme.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<ColorScheme>,
    /// Windowed desktop or borderless single-app embed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chrome: Option<WindowChrome>,
    /// Taskbar placement (`bottom`, `top`, or `hidden`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taskbar: Option<TaskbarPosition>,
    /// Titlebar window controls (`right`, `left`, or `hidden`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_controls: Option<WindowControlsPosition>,
    /// Whether the taskbar shows the agent/human/observe mode dot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode_indicator: Option<bool>,
    /// Whether the taskbar shows the clock.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock: Option<bool>,
    /// Whether desktop and app animations are turned off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reduced_motion: Option<bool>,
    /// When `true`, fields explicitly configured in this theme cannot be
    /// changed by the user in Settings or desktop controls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locked: Option<bool>,
    /// Window corner radius in pixels (`0..=16`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub radius: Option<CornerRadius>,
    /// Optional bounded PNG/SVG data URL or asset path for the taskbar launcher button.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launcher_icon: Option<String>,
    /// Optional custom `.ttf`/`.otf` font path or name for shell labels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font: Option<String>,
    /// Shared brand accent color used across both schemes unless overridden in `light` or `dark`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accent: Option<HexColor>,
    /// Color overrides applied when `mode` is `light`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub light: Option<ThemePalette>,
    /// Color overrides applied when `mode` is `dark`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dark: Option<ThemePalette>,
}

/// The Seat's desktop theme: either `"light"` / `"dark"` shorthand or a full
/// [`ThemeConfig`] with custom light/dark palettes and chrome layout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Theme {
    /// Shorthand (`"light"` or `"dark"`). On `PATCH /v1/seats/:id`, switches
    /// only the active scheme while preserving existing palettes and chrome.
    Mode(ColorScheme),
    /// Full theme configuration.
    Config(Box<ThemeConfig>),
}

impl Default for Theme {
    fn default() -> Self {
        Self::Mode(ColorScheme::Light)
    }
}

impl Theme {
    /// The active [`ColorScheme`] (`Light` when unspecified).
    #[must_use]
    pub fn mode(&self) -> ColorScheme {
        match self {
            Self::Mode(scheme) => *scheme,
            Self::Config(config) => config.mode.unwrap_or_default(),
        }
    }

    /// Whether desktop and app animations are turned off (`false` when
    /// unspecified).
    #[must_use]
    pub fn reduced_motion(&self) -> bool {
        match self {
            Self::Mode(_) => false,
            Self::Config(config) => config.reduced_motion.unwrap_or(false),
        }
    }

    /// Whether fields explicitly configured in this theme are locked against
    /// user edits (`false` when unspecified).
    #[must_use]
    pub fn is_locked(&self) -> bool {
        match self {
            Self::Mode(_) => false,
            Self::Config(config) => config.locked.unwrap_or(false),
        }
    }

    /// Applies a live `PATCH` update. Passing [`Theme::Mode`] flips only the
    /// active light/dark scheme so existing `light`/`dark` palettes and layout
    /// adapt automatically without resending them.
    pub fn apply_update(&mut self, patch: Self) {
        match (self, patch) {
            (Self::Config(current), Self::Mode(scheme)) => {
                current.mode = Some(scheme);
            }
            (slot, next) => {
                *slot = next;
            }
        }
    }
}

/// The Seat's virtual screen.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Viewport {
    /// Width in CSS pixels.
    pub width: u16,
    /// Height in CSS pixels.
    pub height: u16,
    /// Device pixel ratio: the viewer's, when it asks for a screen; the
    /// scale the Seat draws at, 1 or 2, when it says what it shows.
    #[serde(default = "default_dpr")]
    pub dpr: f32,
}

const fn default_dpr() -> f32 {
    1.0
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            width: 1440,
            height: 900,
            dpr: default_dpr(),
        }
    }
}

/// The data disk size, in MiB, of a Seat that names none: 16 GiB.
pub const DEFAULT_DISK_MB: u32 = 16_384;

const fn default_disk_mb() -> u32 {
    DEFAULT_DISK_MB
}

/// The CPU, memory and disk a Seat may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Resources {
    /// Virtual CPUs.
    pub vcpus: u8,
    /// Memory in MiB.
    pub memory_mb: u32,
    /// Size in MiB of a microVM Seat's data disk, which holds its
    /// `/home/seat` and the writable layers of the system directories
    /// installing packages writes to. Sparse: it takes only what is
    /// written. It sizes a disk only when one is made, a Seat's own or a
    /// new profile's `home.ext4`; an existing profile keeps the size it was
    /// made with. [`DEFAULT_DISK_MB`] when left out.
    #[serde(default = "default_disk_mb")]
    pub disk_mb: u32,
}

impl Resources {
    /// [`Resources::disk_mb`] in bytes.
    #[must_use]
    pub fn disk_bytes(self) -> u64 {
        u64::from(self.disk_mb) << 20
    }
}

impl Default for Resources {
    /// Room for a software-rendered browser beside the desktop and its
    /// encoder, which encodes 60 frames a second on threads of its own:
    /// in 1 GiB, a few tabs page out.
    fn default() -> Self {
        Self {
            vcpus: 4,
            memory_mb: 2048,
            disk_mb: DEFAULT_DISK_MB,
        }
    }
}

/// Outbound network access, enforced on the host, never inside the guest.
/// Loopback, private networks, link-local, carrier-grade NAT and cloud
/// metadata addresses stay blocked whatever the policy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RawEgressPolicy", into = "RawEgressPolicy")]
pub enum EgressPolicy {
    /// No outbound traffic: `{"policy":"deny"}`.
    #[default]
    Deny,
    /// Any public host or address: `{"policy":"allow"}`.
    Allow,
    /// Only these hosts (`app.example.com`, `*.internal.local`) or CIDRs:
    /// `{"policy":"allowlist","hosts":[...]}`. An address or CIDR matches
    /// only an address the Seat asks for as such, never a name that
    /// resolves into it.
    Allowlist {
        /// Allowed host names, wildcards or CIDRs.
        hosts: Vec<String>,
    },
}

/// [`EgressPolicy`] on the wire. Every variant is a struct, as serde
/// refuses unknown fields beside the tag only in those: a unit variant
/// would take `{"policy":"allow","hosts":[]}`.
#[derive(Serialize, Deserialize)]
#[serde(tag = "policy", rename_all = "lowercase", deny_unknown_fields)]
enum RawEgressPolicy {
    Deny {},
    Allow {},
    Allowlist { hosts: Vec<String> },
}

impl From<RawEgressPolicy> for EgressPolicy {
    fn from(raw: RawEgressPolicy) -> Self {
        match raw {
            RawEgressPolicy::Deny {} => Self::Deny,
            RawEgressPolicy::Allow {} => Self::Allow,
            RawEgressPolicy::Allowlist { hosts } => Self::Allowlist { hosts },
        }
    }
}

impl From<EgressPolicy> for RawEgressPolicy {
    fn from(policy: EgressPolicy) -> Self {
        match policy {
            EgressPolicy::Deny => Self::Deny {},
            EgressPolicy::Allow => Self::Allow {},
            EgressPolicy::Allowlist { hosts } => Self::Allowlist { hosts },
        }
    }
}

/// The longest [`Launch::Program`] program or argument, in bytes.
pub const LAUNCH_ARG_MAX_LEN: usize = 4096;
/// The most arguments a [`Launch::Program`] takes.
pub const LAUNCH_MAX_ARGS: usize = 64;

/// What to launch inside a Seat (`ControlAction::Launch`): the Seat's
/// browser, at a page or blank, or a desktop program, started directly and
/// never through a shell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawLaunch", into = "RawLaunch")]
pub enum Launch {
    /// The Seat's browser.
    Browser {
        /// The page to open; blank without one.
        url: Option<String>,
    },
    /// A program on the Seat's `PATH`, or at an absolute path.
    Program {
        /// The program: 1 to [`LAUNCH_ARG_MAX_LEN`] bytes with no control
        /// characters.
        program: String,
        /// Its arguments: at most [`LAUNCH_MAX_ARGS`], each at most
        /// [`LAUNCH_ARG_MAX_LEN`] bytes with no NUL.
        args: Vec<String>,
    },
}

/// Invalid [`Launch`] wire payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error(
    "launch takes a `url`, or a `program` of 1 to 4096 bytes with no control characters and at most 64 `args` of up to 4096 bytes with no NUL, not both"
)]
pub struct InvalidLaunch;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLaunch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    program: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    args: Option<Vec<String>>,
}

impl TryFrom<RawLaunch> for Launch {
    type Error = InvalidLaunch;

    fn try_from(raw: RawLaunch) -> Result<Self, Self::Error> {
        match (raw.url, raw.program, raw.args) {
            (url, None, None) => Ok(Self::Browser { url }),
            (None, Some(program), args) => {
                let args = args.unwrap_or_default();
                let valid = !program.is_empty()
                    && program.len() <= LAUNCH_ARG_MAX_LEN
                    && !program.chars().any(char::is_control)
                    && args.len() <= LAUNCH_MAX_ARGS
                    && args
                        .iter()
                        .all(|arg| arg.len() <= LAUNCH_ARG_MAX_LEN && !arg.contains('\0'));
                if valid {
                    Ok(Self::Program { program, args })
                } else {
                    Err(InvalidLaunch)
                }
            }
            _ => Err(InvalidLaunch),
        }
    }
}

impl From<Launch> for RawLaunch {
    fn from(launch: Launch) -> Self {
        match launch {
            Launch::Browser { url } => Self {
                url,
                program: None,
                args: None,
            },
            Launch::Program { program, args } => Self {
                url: None,
                program: Some(program),
                args: (!args.is_empty()).then_some(args),
            },
        }
    }
}

/// The request body of `POST /v1/seats`. Every field has a default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct SeatSpec {
    /// The image to boot, such as `hotseat/default`.
    pub image: String,
    /// The virtual screen.
    pub viewport: Viewport,
    /// Desktop theme, light/dark palettes, and chrome layout.
    pub theme: Theme,
    /// CPU and memory.
    pub resources: Resources,
    /// Outbound network access.
    pub egress: EgressPolicy,
    /// Optional persistent `/home/seat` profile name; omitted uses an ephemeral overlay.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<SeatId>,
    /// Stream the Seat's speaker to viewers.
    pub audio: bool,
    /// Record an MP4 replay of the session.
    pub record: bool,
}

impl Default for SeatSpec {
    fn default() -> Self {
        Self {
            image: "hotseat/default".to_owned(),
            viewport: Viewport::default(),
            theme: Theme::default(),
            resources: Resources::default(),
            egress: EgressPolicy::default(),
            profile: None,
            audio: false,
            record: false,
        }
    }
}

/// The request body of `PATCH /v1/seats/:id` for live settings updates.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateSeatSpec {
    /// Switch light/dark mode (`"light"` / `"dark"`) or replace the theme config live.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<Theme>,
    /// Update host-enforced egress rules live.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub egress: Option<EgressPolicy>,
}

/// A Seat as `GET /v1/seats/:id` returns it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SeatInfo {
    /// The Seat's id.
    pub id: SeatId,
    /// Where it is in its lifecycle.
    pub status: SeatStatus,
    /// Who drives it.
    pub mode: SeatMode,
    /// What it was created with.
    pub spec: SeatSpec,
}

/// A mouse button.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    /// The primary button.
    #[default]
    Left,
    /// The wheel button.
    Middle,
    /// The secondary button.
    Right,
}

/// A point on the virtual screen, in CSS pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Point {
    /// From the left edge.
    pub x: u16,
    /// From the top edge.
    pub y: u16,
}

/// Bounding box of an accessibility element in CSS pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct A11yBounds {
    /// Left edge.
    pub x: u16,
    /// Top edge.
    pub y: u16,
    /// Width.
    pub width: u16,
    /// Height.
    pub height: u16,
}

/// One node from the active window's accessibility tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct A11yNode {
    /// Snapshot-scoped handle passed to `click({ ref })` (e.g. `"e14"`).
    #[serde(rename = "ref")]
    pub element_ref: String,
    /// Accessible role (e.g. `"button"`, `"textbox"`, `"link"`).
    pub role: String,
    /// Accessible label or name.
    pub name: String,
    /// Bounding box, when exposed by the application.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<A11yBounds>,
    /// Child accessibility nodes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Self>,
}

/// Response returned by `ControlAction::A11yTree`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct A11yTree {
    /// Window this accessibility tree belongs to (matches `Windows` / `FocusWindow`).
    pub window_id: String,
    /// Root accessibility nodes for the inspected window.
    pub nodes: Vec<A11yNode>,
}

/// One open window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WindowInfo {
    /// Its stable id, as `FocusWindow` takes it.
    pub id: String,
    /// Its title.
    pub title: String,
    /// The app's id, such as `chromium`.
    pub app_id: String,
    /// Whether it has keyboard focus.
    pub focused: bool,
    /// Whether it is minimized to the taskbar.
    pub minimized: bool,
    /// Its frame's left edge.
    pub x: i32,
    /// Its frame's top edge.
    pub y: i32,
    /// Its frame's width.
    pub width: u32,
    /// Its frame's height.
    pub height: u32,
}

/// Where a click lands: exact CSS coordinates or an accessibility element ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClickTarget {
    /// Pixel coordinates on the virtual screen.
    Point(Point),
    /// Accessibility element ref returned by [`A11yTree`] (e.g. `"e14"`).
    Ref(String),
}

/// How many times a click presses the button: once, or twice for a
/// double click. `1` or `2` on the wire.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub enum ClickCount {
    /// A single click.
    #[default]
    Single,
    /// A double click.
    Double,
}

/// A click count other than `1` or `2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("clicks is 1 or 2")]
pub struct InvalidClickCount;

impl ClickCount {
    /// How many times the button is pressed.
    #[must_use]
    pub const fn presses(self) -> u8 {
        match self {
            Self::Single => 1,
            Self::Double => 2,
        }
    }
}

impl TryFrom<u8> for ClickCount {
    type Error = InvalidClickCount;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Single),
            2 => Ok(Self::Double),
            _ => Err(InvalidClickCount),
        }
    }
}

impl From<ClickCount> for u8 {
    fn from(count: ClickCount) -> Self {
        count.presses()
    }
}

/// Parameters of [`ControlAction::Click`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawClickAction", into = "RawClickAction")]
pub struct ClickAction {
    /// Pixel point or accessibility element ref.
    pub target: ClickTarget,
    /// Which mouse button to click.
    pub button: MouseButton,
    /// A single or a double click.
    pub clicks: ClickCount,
    /// The window that must have focus, or the click is refused with
    /// `window_focus_mismatch`.
    pub expected_window_id: Option<String>,
}

impl ClickAction {
    /// A single left click on `target`, whatever has focus.
    #[must_use]
    pub const fn left(target: ClickTarget) -> Self {
        Self {
            target,
            button: MouseButton::Left,
            clicks: ClickCount::Single,
            expected_window_id: None,
        }
    }
}

/// Invalid [`ClickAction`] wire payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("click requires either `x` and `y` or a non-empty `ref`, not both")]
pub struct InvalidClickAction;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawClickAction {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    x: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    y: Option<u16>,
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    element_ref: Option<String>,
    #[serde(default)]
    button: MouseButton,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clicks: Option<ClickCount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_window_id: Option<String>,
}

impl TryFrom<RawClickAction> for ClickAction {
    type Error = InvalidClickAction;

    fn try_from(raw: RawClickAction) -> Result<Self, Self::Error> {
        let target = match (raw.x, raw.y, raw.element_ref) {
            (Some(x), Some(y), None) => ClickTarget::Point(Point { x, y }),
            (None, None, Some(element_ref)) if !element_ref.is_empty() => {
                ClickTarget::Ref(element_ref)
            }
            _ => return Err(InvalidClickAction),
        };
        Ok(Self {
            target,
            button: raw.button,
            clicks: raw.clicks.unwrap_or_default(),
            expected_window_id: raw.expected_window_id,
        })
    }
}

impl From<ClickAction> for RawClickAction {
    fn from(click: ClickAction) -> Self {
        let (x, y, element_ref) = match click.target {
            ClickTarget::Point(Point { x, y }) => (Some(x), Some(y), None),
            ClickTarget::Ref(element_ref) => (None, None, Some(element_ref)),
        };
        Self {
            x,
            y,
            element_ref,
            button: click.button,
            // A single click, the default, goes unsaid.
            clicks: (click.clicks != ClickCount::Single).then_some(click.clicks),
            expected_window_id: click.expected_window_id,
        }
    }
}

/// Text that must never be shown: its `Debug` is `[REDACTED]`, it has no
/// `Display`, and [`ControlAction::redacted`] replaces it before an action
/// is reported. It serializes as the plain string, so it reaches the guest.
/// It deserializes from a string only, and refuses anything else without
/// naming the value, so a secret sent as a number never lands in an error.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    /// What a redacted secret reads as.
    pub const REDACTED: &'static str = "[REDACTED]";

    /// Wraps `secret`.
    #[must_use]
    pub fn new(secret: impl Into<String>) -> Self {
        Self(secret.into())
    }

    /// The secret itself, for the one place that types it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(Self::REDACTED)
    }
}

impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // `deserialize_any`, not `deserialize_string`: a format's own
        // string path reports a mismatch with the value it found (serde_json
        // says "invalid type: integer `482913`"), and so do serde's default
        // `visit_*` methods. Every one is overridden below to say nothing of
        // the value.
        deserializer.deserialize_any(SecretVisitor)
    }
}

/// Takes a string and refuses everything else without naming it.
struct SecretVisitor;

impl SecretVisitor {
    fn refuse<T, E: serde::de::Error>() -> Result<T, E> {
        Err(E::custom("a secret must be a string"))
    }
}

impl<'de> serde::de::Visitor<'de> for SecretVisitor {
    type Value = SecretString;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a string")
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<SecretString, E> {
        Ok(SecretString::new(v))
    }

    fn visit_string<E: serde::de::Error>(self, v: String) -> Result<SecretString, E> {
        Ok(SecretString(v))
    }

    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<SecretString, E> {
        Self::refuse()
    }

    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<SecretString, E> {
        Self::refuse()
    }

    fn visit_i128<E: serde::de::Error>(self, _: i128) -> Result<SecretString, E> {
        Self::refuse()
    }

    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<SecretString, E> {
        Self::refuse()
    }

    fn visit_u128<E: serde::de::Error>(self, _: u128) -> Result<SecretString, E> {
        Self::refuse()
    }

    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<SecretString, E> {
        Self::refuse()
    }

    fn visit_bytes<E: serde::de::Error>(self, _: &[u8]) -> Result<SecretString, E> {
        Self::refuse()
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<SecretString, E> {
        Self::refuse()
    }

    fn visit_some<D: serde::Deserializer<'de>>(self, _: D) -> Result<SecretString, D::Error> {
        Self::refuse()
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<SecretString, E> {
        Self::refuse()
    }

    fn visit_newtype_struct<D: serde::Deserializer<'de>>(
        self,
        _: D,
    ) -> Result<SecretString, D::Error> {
        Self::refuse()
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, _: A) -> Result<SecretString, A::Error> {
        Self::refuse()
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, _: A) -> Result<SecretString, A::Error> {
        Self::refuse()
    }

    fn visit_enum<A: serde::de::EnumAccess<'de>>(self, _: A) -> Result<SecretString, A::Error> {
        Self::refuse()
    }
}

/// The longest [`ControlAction::Wait`], in milliseconds: 10 seconds.
pub const MAX_WAIT_MS: u32 = 10_000;

/// How long a [`ControlAction::Wait`] waits: at most [`MAX_WAIT_MS`]
/// milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct WaitMs(u32);

/// A wait longer than [`MAX_WAIT_MS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("a wait is at most {MAX_WAIT_MS} milliseconds")]
pub struct InvalidWait;

impl WaitMs {
    /// Milliseconds.
    #[must_use]
    pub const fn millis(self) -> u32 {
        self.0
    }
}

impl TryFrom<u32> for WaitMs {
    type Error = InvalidWait;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        if value <= MAX_WAIT_MS {
            Ok(Self(value))
        } else {
            Err(InvalidWait)
        }
    }
}

impl From<WaitMs> for u32 {
    fn from(wait: WaitMs) -> Self {
        wait.0
    }
}

/// How deep an accessibility tree goes by default.
pub const DEFAULT_A11Y_DEPTH: u8 = 12;
/// The deepest accessibility tree.
pub const MAX_A11Y_DEPTH: u8 = 32;

/// How many levels of an accessibility tree to read: `1` to
/// [`MAX_A11Y_DEPTH`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct A11yDepth(u8);

/// A depth outside `1..=32`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("maxDepth is 1 to {MAX_A11Y_DEPTH}")]
pub struct InvalidA11yDepth;

impl A11yDepth {
    /// Levels.
    #[must_use]
    pub const fn levels(self) -> u8 {
        self.0
    }
}

impl Default for A11yDepth {
    fn default() -> Self {
        Self(DEFAULT_A11Y_DEPTH)
    }
}

impl TryFrom<u8> for A11yDepth {
    type Error = InvalidA11yDepth;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        if (1..=MAX_A11Y_DEPTH).contains(&value) {
            Ok(Self(value))
        } else {
            Err(InvalidA11yDepth)
        }
    }
}

impl From<A11yDepth> for u8 {
    fn from(depth: A11yDepth) -> Self {
        depth.0
    }
}

/// The longest [`CdpMethod`], in bytes.
pub const CDP_METHOD_MAX_LEN: usize = 256;
/// The longest [`CdpTarget`], in bytes.
pub const CDP_TARGET_MAX_LEN: usize = 128;

/// A Chrome `DevTools` Protocol method, such as `Runtime.evaluate`: 1 to
/// [`CDP_METHOD_MAX_LEN`] bytes with no control characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CdpMethod(String);

/// A string that is not a valid [`CdpMethod`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("a CDP method is 1 to 256 bytes with no control characters")]
pub struct InvalidCdpMethod;

impl CdpMethod {
    /// The method as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for CdpMethod {
    type Error = InvalidCdpMethod;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let valid = !value.is_empty()
            && value.len() <= CDP_METHOD_MAX_LEN
            && !value.chars().any(char::is_control);
        if valid {
            Ok(Self(value))
        } else {
            Err(InvalidCdpMethod)
        }
    }
}

impl From<CdpMethod> for String {
    fn from(method: CdpMethod) -> Self {
        method.0
    }
}

/// A browser target's id, as `/json/list` names it: 1 to
/// [`CDP_TARGET_MAX_LEN`] characters of `A-Z`, `a-z`, `0-9`, `.`, `_` or
/// `-`, so it is safe in a query string and a URL path as is.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CdpTarget(String);

/// A string that is not a valid [`CdpTarget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("a CDP target id is 1 to 128 characters of A-Z, a-z, 0-9, '.', '_' or '-'")]
pub struct InvalidCdpTarget;

impl CdpTarget {
    /// The id as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for CdpTarget {
    type Error = InvalidCdpTarget;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let valid = !value.is_empty()
            && value.len() <= CDP_TARGET_MAX_LEN
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
        if valid {
            Ok(Self(value))
        } else {
            Err(InvalidCdpTarget)
        }
    }
}

impl FromStr for CdpTarget {
    type Err = InvalidCdpTarget;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::try_from(value.to_owned())
    }
}

impl From<CdpTarget> for String {
    fn from(target: CdpTarget) -> Self {
        target.0
    }
}

impl fmt::Display for CdpTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One agent action (`POST /v1/seats/:id/actions`, or an MCP tool). Input
/// actions fail with `seat_in_human_mode` while a person drives. Those
/// with an `expectedWindowId` fail with `window_focus_mismatch`, sending no
/// input, unless that window has focus.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ControlAction {
    /// Capture the screen as an image.
    Screenshot,
    /// Click at a coordinate or an accessibility element ref.
    Click(ClickAction),
    /// Move the pointer.
    Move {
        /// From the left edge.
        x: u16,
        /// From the top edge.
        y: u16,
    },
    /// Press at one point and release at another.
    Drag {
        /// Where the drag starts.
        from: Point,
        /// Where it ends.
        to: Point,
        /// The window that must have focus.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_window_id: Option<String>,
    },
    /// Scroll at a point.
    Scroll {
        /// From the left edge.
        x: u16,
        /// From the top edge.
        y: u16,
        /// Horizontal distance in pixels.
        dx: i32,
        /// Vertical distance in pixels.
        dy: i32,
        /// The window that must have focus.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_window_id: Option<String>,
    },
    /// Type text.
    Type {
        /// The text, as typed.
        text: String,
        /// The window that must have focus.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_window_id: Option<String>,
    },
    /// Type a secret, such as a password: never logged, and reported on
    /// the events as `[REDACTED]`.
    TypeSecret {
        /// The secret.
        secret: SecretString,
        /// The window that must have focus.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_window_id: Option<String>,
    },
    /// Press a key chord, such as `Ctrl+C` or `Enter`.
    Key {
        /// The chord.
        chord: String,
        /// The window that must have focus.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_window_id: Option<String>,
    },
    /// Wait, such as for a page to load, then answer.
    Wait {
        /// How long.
        ms: WaitMs,
    },
    /// Read a window's accessibility tree: the focused one by default.
    /// Each read numbers its elements afresh (`e1`, `e2`, ...), and only
    /// the last read's refs can be clicked.
    A11yTree {
        /// The window, as `Windows` lists it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_id: Option<String>,
        /// How many levels to read; [`DEFAULT_A11Y_DEPTH`] by default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_depth: Option<A11yDepth>,
        /// Only elements of these roles, matched without regard to case;
        /// the others give way to their matching descendants.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        roles: Option<Vec<String>>,
    },
    /// List the open windows.
    Windows,
    /// Focus a window.
    FocusWindow {
        /// The window, as `Windows` lists it.
        window_id: String,
    },
    /// Open a page in the Seat's browser, or start a program.
    Launch(Launch),
    /// Read the clipboard's text.
    ClipboardGet,
    /// Replace the clipboard's text.
    ClipboardSet {
        /// The new text.
        text: String,
    },
    /// Hand the Seat to a person.
    RequestHuman {
        /// Why, shown to the person.
        reason: String,
    },
    /// Run one Chrome `DevTools` Protocol command in the Seat's browser,
    /// such as `Runtime.evaluate`. It can change anything in the browser,
    /// so it runs only while the agent drives.
    Cdp {
        /// The method.
        method: CdpMethod,
        /// Its parameters: an object, or nothing.
        #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
        params: serde_json::Value,
        /// The target to run it in; the first page without one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<CdpTarget>,
    },
}

impl ControlAction {
    /// The window that must have focus for the action to run, if it names
    /// one.
    #[must_use]
    pub fn expected_window_id(&self) -> Option<&str> {
        match self {
            Self::Click(ClickAction {
                expected_window_id, ..
            })
            | Self::Drag {
                expected_window_id, ..
            }
            | Self::Scroll {
                expected_window_id, ..
            }
            | Self::Type {
                expected_window_id, ..
            }
            | Self::TypeSecret {
                expected_window_id, ..
            }
            | Self::Key {
                expected_window_id, ..
            } => expected_window_id.as_deref(),
            _ => None,
        }
    }

    /// The action as it may be reported: a secret reads
    /// [`SecretString::REDACTED`].
    #[must_use]
    pub fn redacted(self) -> Self {
        match self {
            Self::TypeSecret {
                expected_window_id, ..
            } => Self::TypeSecret {
                secret: SecretString::new(SecretString::REDACTED),
                expected_window_id,
            },
            other => other,
        }
    }
}

/// One event on `WS /v1/seats/:id/events`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SeatEvent {
    /// The Seat moved in its lifecycle.
    StatusChanged {
        /// The new status.
        status: SeatStatus,
    },
    /// Someone else drives now.
    ModeChanged {
        /// The previous mode.
        from: SeatMode,
        /// The new mode.
        to: SeatMode,
        /// Who switched it.
        actor_id: String,
        /// What the person left for the agent on hand back.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// An action ran, a secret in it redacted.
    ActionPerformed {
        /// Who ran it.
        actor_id: String,
        /// What ran.
        action: ControlAction,
    },
    /// A window opened, closed, was retitled, minimized or restored, or
    /// focus moved.
    WindowChanged {
        /// The open windows now, bottom to top.
        windows: Vec<WindowInfo>,
    },
    /// The agent asked for a person.
    HumanRequested {
        /// Why, shown to the person.
        reason: String,
    },
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn to_json<T: Serialize>(value: &T) -> Value {
        serde_json::to_value(value).expect("serializes")
    }

    #[test]
    fn seat_id_accepts_url_safe_ids() {
        for id in ["a", "seat_01jx3", "my-seat-2", &"x".repeat(SEAT_ID_MAX_LEN)] {
            assert_eq!(id.parse::<SeatId>().map(String::from), Ok(id.to_owned()));
        }
    }

    #[test]
    fn seat_id_refuses_anything_else() {
        let too_long = "x".repeat(SEAT_ID_MAX_LEN + 1);
        for id in ["", "Seat", "a/b", "a b", "../etc", "seät", &too_long] {
            assert_eq!(id.parse::<SeatId>(), Err(InvalidSeatId), "{id:?}");
        }
        assert!(serde_json::from_value::<SeatId>(json!("A/B")).is_err());
    }

    #[test]
    fn hex_color_and_corner_radius_validate_at_the_boundary() {
        assert_eq!(
            "#635BFF".parse::<HexColor>().map(String::from),
            Ok("#635BFF".to_owned())
        );
        for bad in ["", "635BFF", "#fff", "#GGGGGG", "#12345678"] {
            assert_eq!(bad.parse::<HexColor>(), Err(InvalidHexColor), "{bad:?}");
        }
        assert_eq!(CornerRadius::try_from(0).map(CornerRadius::pixels), Ok(0));
        assert_eq!(
            CornerRadius::try_from(MAX_CORNER_RADIUS).map(CornerRadius::pixels),
            Ok(MAX_CORNER_RADIUS)
        );
        assert_eq!(
            CornerRadius::try_from(MAX_CORNER_RADIUS + 1),
            Err(InvalidCornerRadius)
        );
    }

    #[test]
    fn wallpapers_are_presets_or_bounded_webp_data_urls() {
        assert_eq!(
            Wallpaper::default(),
            Wallpaper::Preset(WallpaperPreset::Mist)
        );
        for preset in WallpaperPreset::ALL {
            assert_eq!(to_json(&Wallpaper::Preset(preset)), json!(preset.as_str()));
        }
        let webp = |len: usize| {
            let mut bytes = b"RIFF\0\0\0\0WEBP".to_vec();
            bytes.resize(len, 0);
            bytes
        };
        let png = |len: usize| {
            let mut bytes = PNG_SIGNATURE.to_vec();
            bytes.resize(len, 0);
            bytes
        };
        let webp_url = |bytes: &[u8]| format!("{WEBP_DATA_URL}{}", STANDARD.encode(bytes));
        let png_url = |bytes: &[u8]| format!("{PNG_DATA_URL}{}", STANDARD.encode(bytes));
        for largest in [
            webp_url(&webp(MAX_WALLPAPER_BYTES)),
            png_url(&png(MAX_WALLPAPER_BYTES)),
        ] {
            let wallpaper: Wallpaper = largest.parse().expect("the largest image");
            assert_eq!(String::from(wallpaper), largest);
        }
        for bad in [
            String::new(),
            "Mist".to_owned(),
            "#F6F9FC".to_owned(),
            "data:image/webp;base64,".to_owned(),
            "data:image/png;base64,".to_owned(),
            "data:image/webp;base64,not base64!".to_owned(),
            webp_url(&webp(MAX_WALLPAPER_BYTES + 1)),
            png_url(&png(MAX_WALLPAPER_BYTES + 1)),
            webp_url(&png(64)),
            png_url(&webp(64)),
        ] {
            assert_eq!(bad.parse::<Wallpaper>(), Err(InvalidWallpaper), "{bad:.40}");
        }
    }

    #[test]
    fn modes_serialize_lowercase() {
        assert_eq!(to_json(&SeatMode::Agent), json!("agent"));
        assert_eq!(to_json(&SeatMode::Human), json!("human"));
        assert_eq!(to_json(&SeatMode::Observe), json!("observe"));
        assert_eq!(to_json(&SeatStatus::Paused), json!("paused"));
        assert_eq!(to_json(&ColorScheme::Dark), json!("dark"));
        assert_eq!(to_json(&Theme::Mode(ColorScheme::Dark)), json!("dark"));
        assert_eq!(to_json(&WindowChrome::Borderless), json!("borderless"));
    }

    #[test]
    fn empty_spec_takes_every_default() {
        let spec: SeatSpec = serde_json::from_value(json!({})).expect("parses");
        assert_eq!(spec, SeatSpec::default());
        assert_eq!(spec.egress, EgressPolicy::Deny);
        assert_eq!(spec.theme.mode(), ColorScheme::Light);
    }

    #[test]
    fn spec_reads_the_documented_request_and_flips_mode_without_losing_palettes() {
        let mut spec: SeatSpec = serde_json::from_value(json!({
            "image": "hotseat/default",
            "viewport": { "width": 1280, "height": 800 },
            "theme": {
                "mode": "light",
                "chrome": "windowed",
                "taskbar": "bottom",
                "windowControls": "right",
                "reducedMotion": true,
                "locked": true,
                "radius": 10,
                "accent": "#635BFF",
                "light": { "wallpaper": "mesh", "surface": "#FFFFFF" },
                "dark": { "wallpaper": "dunes", "surface": "#131929", "accent": "#818CF8" }
            },
            "resources": { "vcpus": 4, "memoryMb": 2048 },
            "egress": { "policy": "allowlist", "hosts": ["app.example.com", "*.internal.local"] },
            "profile": "finance-prod",
            "audio": true,
            "record": true
        }))
        .expect("parses");

        assert_eq!(spec.theme.mode(), ColorScheme::Light);
        assert!(spec.theme.reduced_motion());
        assert!(spec.theme.is_locked());
        // A spec that names no disk size gets the default, and says it.
        assert_eq!(spec.resources.disk_mb, DEFAULT_DISK_MB);
        assert_eq!(to_json(&spec)["resources"]["diskMb"], DEFAULT_DISK_MB);
        assert_eq!(to_json(&spec)["theme"]["reducedMotion"], true);
        assert_eq!(to_json(&spec)["theme"]["locked"], true);
        assert_eq!(
            serde_json::from_value::<SeatSpec>(to_json(&spec)).expect("round-trips"),
            spec
        );

        // Updating with `"dark"` preserves palettes, reducedMotion, locked and chrome layout.
        spec.theme.apply_update(Theme::Mode(ColorScheme::Dark));
        assert_eq!(spec.theme.mode(), ColorScheme::Dark);
        assert!(spec.theme.reduced_motion());
        assert!(spec.theme.is_locked());
        let config = match &spec.theme {
            Theme::Config(config) => Some(config),
            Theme::Mode(_) => None,
        }
        .expect("custom theme config remains intact");
        assert_eq!(config.radius, Some(CornerRadius::try_from(10).expect("ok")));
        assert!(config.dark.is_some());
    }

    #[test]
    fn egress_policies_are_tagged_by_policy() {
        let cases = [
            (EgressPolicy::Deny, json!({ "policy": "deny" })),
            (EgressPolicy::Allow, json!({ "policy": "allow" })),
            (
                EgressPolicy::Allowlist {
                    hosts: vec!["github.com".to_owned(), "*.openai.com".to_owned()],
                },
                json!({ "policy": "allowlist", "hosts": ["github.com", "*.openai.com"] }),
            ),
        ];
        for (policy, wire) in cases {
            assert_eq!(to_json(&policy), wire);
            assert_eq!(
                serde_json::from_value::<EgressPolicy>(wire).expect("parses"),
                policy
            );
        }
        for bad in [
            json!({ "policy": "allow", "hosts": [] }),
            json!({ "policy": "deny", "hosts": [] }),
            json!({ "policy": "Allow" }),
            json!({ "policy": "allowlist" }),
            json!({ "policy": "allowlist", "hosts": [], "extra": 1 }),
            json!({}),
        ] {
            assert!(
                serde_json::from_value::<EgressPolicy>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn spec_refuses_unknown_and_invalid_fields() {
        for bad in [
            json!({ "imgae": "x" }),
            json!({ "launch": { "url": "https://example.com" } }),
            json!({ "desktop": { "mode": "windowed" } }),
            json!({ "egress": { "policy": "open" } }),
            json!({ "theme": "neon" }),
            json!({ "theme": { "accent": "red" } }),
            json!({ "theme": { "radius": 24 } }),
            json!({ "theme": { "dark": { "surface": "#fff" } } }),
            json!({ "theme": { "light": { "wallpaper": "#F6F9FC" } } }),
            json!({ "profile": "../escape" }),
        ] {
            assert!(
                serde_json::from_value::<SeatSpec>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn actions_are_tagged_snake_case_with_camel_case_fields() {
        let cases = [
            (ControlAction::Screenshot, json!({ "type": "screenshot" })),
            (
                ControlAction::Click(ClickAction::left(ClickTarget::Point(Point {
                    x: 420,
                    y: 180,
                }))),
                json!({ "type": "click", "x": 420, "y": 180, "button": "left" }),
            ),
            (
                ControlAction::Click(ClickAction {
                    target: ClickTarget::Ref("e14".to_owned()),
                    button: MouseButton::Right,
                    clicks: ClickCount::Double,
                    expected_window_id: Some("7".to_owned()),
                }),
                json!({
                    "type": "click",
                    "ref": "e14",
                    "button": "right",
                    "clicks": 2,
                    "expectedWindowId": "7"
                }),
            ),
            (
                ControlAction::Drag {
                    from: Point { x: 1, y: 2 },
                    to: Point { x: 3, y: 4 },
                    expected_window_id: None,
                },
                json!({ "type": "drag", "from": { "x": 1, "y": 2 }, "to": { "x": 3, "y": 4 } }),
            ),
            (
                ControlAction::FocusWindow {
                    window_id: "w1".to_owned(),
                },
                json!({ "type": "focus_window", "windowId": "w1" }),
            ),
            (
                ControlAction::Launch(Launch::Browser {
                    url: Some("https://example.com".to_owned()),
                }),
                json!({ "type": "launch", "url": "https://example.com" }),
            ),
            (
                ControlAction::RequestHuman {
                    reason: "MFA code".to_owned(),
                },
                json!({ "type": "request_human", "reason": "MFA code" }),
            ),
            (
                ControlAction::Cdp {
                    method: CdpMethod::try_from("Runtime.evaluate".to_owned()).expect("valid"),
                    params: json!({ "expression": "1+1" }),
                    target: Some("ABC123".parse().expect("valid")),
                },
                json!({
                    "type": "cdp",
                    "method": "Runtime.evaluate",
                    "params": { "expression": "1+1" },
                    "target": "ABC123"
                }),
            ),
            (
                ControlAction::Cdp {
                    method: CdpMethod::try_from("Page.reload".to_owned()).expect("valid"),
                    params: Value::Null,
                    target: None,
                },
                json!({ "type": "cdp", "method": "Page.reload" }),
            ),
        ];
        for (action, wire) in cases {
            assert_eq!(to_json(&action), wire);
            assert_eq!(
                serde_json::from_value::<ControlAction>(wire).expect("parses"),
                action
            );
        }
    }

    #[test]
    fn guarded_secret_waiting_reading_and_launching_actions_round_trip() {
        let cases = [
            (
                ControlAction::Type {
                    text: "hi".to_owned(),
                    expected_window_id: Some("3".to_owned()),
                },
                json!({ "type": "type", "text": "hi", "expectedWindowId": "3" }),
            ),
            (
                ControlAction::TypeSecret {
                    secret: SecretString::new("hunter2"),
                    expected_window_id: None,
                },
                json!({ "type": "type_secret", "secret": "hunter2" }),
            ),
            (
                ControlAction::Wait {
                    ms: WaitMs::try_from(250).expect("valid"),
                },
                json!({ "type": "wait", "ms": 250 }),
            ),
            (
                ControlAction::A11yTree {
                    window_id: None,
                    max_depth: None,
                    roles: None,
                },
                json!({ "type": "a11y_tree" }),
            ),
            (
                ControlAction::A11yTree {
                    window_id: Some("4".to_owned()),
                    max_depth: Some(A11yDepth::try_from(3).expect("valid")),
                    roles: Some(vec!["button".to_owned()]),
                },
                json!({ "type": "a11y_tree", "windowId": "4", "maxDepth": 3, "roles": ["button"] }),
            ),
            (
                ControlAction::Launch(Launch::Browser { url: None }),
                json!({ "type": "launch" }),
            ),
            (
                ControlAction::Launch(Launch::Program {
                    program: "foot".to_owned(),
                    args: vec!["-e".to_owned(), "top".to_owned()],
                }),
                json!({ "type": "launch", "program": "foot", "args": ["-e", "top"] }),
            ),
            (
                ControlAction::Launch(Launch::Program {
                    program: "foot".to_owned(),
                    args: Vec::new(),
                }),
                json!({ "type": "launch", "program": "foot" }),
            ),
        ];
        for (action, wire) in cases {
            assert_eq!(to_json(&action), wire);
            assert_eq!(
                serde_json::from_value::<ControlAction>(wire).expect("parses"),
                action
            );
        }
    }

    #[test]
    fn click_defaults_to_the_left_button_for_both_targets() {
        let by_point: ControlAction =
            serde_json::from_value(json!({ "type": "click", "x": 1, "y": 2 })).expect("parses");
        assert_eq!(
            by_point,
            ControlAction::Click(ClickAction::left(ClickTarget::Point(Point { x: 1, y: 2 })))
        );
        let by_ref: ControlAction =
            serde_json::from_value(json!({ "type": "click", "ref": "e3" })).expect("parses");
        assert_eq!(
            by_ref,
            ControlAction::Click(ClickAction::left(ClickTarget::Ref("e3".to_owned())))
        );
    }

    #[test]
    fn actions_refuse_out_of_range_ambiguous_and_unknown_input() {
        for wire in [
            json!({ "type": "click" }),
            json!({ "type": "click", "x": 1 }),
            json!({ "type": "click", "ref": "" }),
            json!({ "type": "click", "x": 1, "y": 2, "ref": "e1" }),
            json!({ "type": "click", "x": -1, "y": 0 }),
            json!({ "type": "click", "x": 70000, "y": 0 }),
            json!({ "type": "explode" }),
            json!({ "type": "type", "text": "a", "extra": true }),
            json!({ "type": "cdp" }),
            json!({ "type": "cdp", "method": "" }),
            json!({ "type": "cdp", "method": "Runtime.evaluate\n" }),
            json!({ "type": "cdp", "method": "x".repeat(CDP_METHOD_MAX_LEN + 1) }),
            json!({ "type": "cdp", "method": "Page.reload", "target": "../x" }),
            json!({ "type": "cdp", "method": "Page.reload", "target": "" }),
            json!({ "type": "click", "x": 1, "y": 2, "clicks": 0 }),
            json!({ "type": "click", "x": 1, "y": 2, "clicks": 3 }),
            json!({ "type": "wait", "ms": MAX_WAIT_MS + 1 }),
            json!({ "type": "wait" }),
            json!({ "type": "a11y_tree", "maxDepth": 0 }),
            json!({ "type": "a11y_tree", "maxDepth": MAX_A11Y_DEPTH + 1 }),
            json!({ "type": "type_secret" }),
            json!({ "type": "launch", "url": "https://a.example", "program": "foot" }),
            json!({ "type": "launch", "args": ["x"] }),
            json!({ "type": "launch", "program": "" }),
            json!({ "type": "launch", "program": "foot\n" }),
            json!({ "type": "launch", "program": "foot", "args": ["a\u{0}b"] }),
            json!({ "type": "launch", "program": "foot", "args": vec!["x"; LAUNCH_MAX_ARGS + 1] }),
            json!({ "type": "launch", "program": "x".repeat(LAUNCH_ARG_MAX_LEN + 1) }),
        ] {
            assert!(
                serde_json::from_value::<ControlAction>(wire.clone()).is_err(),
                "{wire}"
            );
        }
    }

    #[test]
    fn a_secret_that_is_not_a_string_is_refused_without_its_value() {
        for secret in [
            json!(482_913),
            json!(-482_913),
            json!(4829.13),
            json!(true),
            json!(null),
            json!([482_913]),
            json!({ "pin": 482_913 }),
        ] {
            let wire = json!({ "type": "type_secret", "secret": secret });
            let error = serde_json::from_value::<ControlAction>(wire.clone())
                .expect_err("refused")
                .to_string();
            assert!(!error.contains("482"), "{wire}: {error}");
            assert!(
                error.contains("a secret must be a string"),
                "{wire}: {error}"
            );
            // From text, not only from a `Value`.
            let error = serde_json::from_str::<ControlAction>(&wire.to_string())
                .expect_err("refused")
                .to_string();
            assert!(!error.contains("482"), "{wire}: {error}");
        }
        let direct = serde_json::from_str::<SecretString>("482913")
            .expect_err("refused")
            .to_string();
        assert!(!direct.contains("482"), "{direct}");
        assert_eq!(
            serde_json::from_str::<SecretString>("\"482913\"")
                .expect("a string")
                .expose(),
            "482913"
        );
    }

    #[test]
    fn a_secret_never_shows_in_debug_or_reported_actions() {
        let action = ControlAction::TypeSecret {
            secret: SecretString::new("hunter2"),
            expected_window_id: Some("9".to_owned()),
        };
        let debug = format!("{action:?}");
        assert!(!debug.contains("hunter2"), "{debug}");
        assert!(debug.contains("[REDACTED]"), "{debug}");
        let event = SeatEvent::ActionPerformed {
            actor_id: "agent".to_owned(),
            action: action.clone().redacted(),
        };
        assert_eq!(
            to_json(&event),
            json!({
                "type": "action_performed",
                "actorId": "agent",
                "action": { "type": "type_secret", "secret": "[REDACTED]", "expectedWindowId": "9" }
            })
        );
        assert_eq!(action.expected_window_id(), Some("9"));
        // Every other action is reported as it ran.
        let typed = ControlAction::Type {
            text: "hi".to_owned(),
            expected_window_id: None,
        };
        assert_eq!(typed.clone().redacted(), typed);
    }

    #[test]
    fn window_and_human_events_round_trip() {
        let cases = [
            (
                SeatEvent::WindowChanged {
                    windows: vec![WindowInfo {
                        id: "1".to_owned(),
                        title: "Inbox".to_owned(),
                        app_id: "mail".to_owned(),
                        focused: true,
                        minimized: false,
                        x: 0,
                        y: 0,
                        width: 640,
                        height: 480,
                    }],
                },
                json!({
                    "type": "window_changed",
                    "windows": [{
                        "id": "1", "title": "Inbox", "appId": "mail", "focused": true,
                        "minimized": false, "x": 0, "y": 0, "width": 640, "height": 480
                    }]
                }),
            ),
            (
                SeatEvent::HumanRequested {
                    reason: "MFA code".to_owned(),
                },
                json!({ "type": "human_requested", "reason": "MFA code" }),
            ),
        ];
        for (event, wire) in cases {
            assert_eq!(to_json(&event), wire);
            assert_eq!(
                serde_json::from_value::<SeatEvent>(wire).expect("parses"),
                event
            );
        }
    }

    #[test]
    fn mode_changed_event_round_trips() {
        let event = SeatEvent::ModeChanged {
            from: SeatMode::Human,
            to: SeatMode::Agent,
            actor_id: "user_1".to_owned(),
            note: Some("MFA completed".to_owned()),
        };
        let wire = json!({
            "type": "mode_changed",
            "from": "human",
            "to": "agent",
            "actorId": "user_1",
            "note": "MFA completed"
        });
        assert_eq!(to_json(&event), wire);
        assert_eq!(
            serde_json::from_value::<SeatEvent>(wire).expect("parses"),
            event
        );
    }
}
