//! JSON types of the host's HTTP, event and MCP APIs.
//!
//! Fields are `camelCase` and enum values `snake_case` on the wire, so the
//! TypeScript SDK reads them without renaming.

use std::fmt;
use std::str::FromStr;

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
    /// Desktop backdrop color (`#RRGGBB`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wallpaper: Option<HexColor>,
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
    /// Window top corner radius in pixels (`0..=16`).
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
    /// Device pixel ratio.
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

/// The CPU and memory a Seat may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Resources {
    /// Virtual CPUs.
    pub vcpus: u8,
    /// Memory in MiB.
    pub memory_mb: u32,
}

impl Default for Resources {
    fn default() -> Self {
        Self {
            vcpus: 2,
            memory_mb: 1024,
        }
    }
}

/// Outbound network access, enforced on the host, never inside the guest.
/// Cloud metadata addresses and the host's loopback stay blocked either way.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "policy", rename_all = "lowercase", deny_unknown_fields)]
pub enum EgressPolicy {
    /// No outbound traffic.
    #[default]
    Deny,
    /// Only these hosts (`app.example.com`, `*.internal.local`) or CIDRs. An
    /// address or CIDR matches only an address the Seat asks for as such,
    /// never a name that resolves into it.
    Allowlist {
        /// Allowed host names, wildcards or CIDRs.
        hosts: Vec<String>,
    },
}

/// What to launch inside a Seat (`ControlAction::Launch`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Launch {
    /// The page to open in the Seat's browser.
    pub url: String,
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

/// Where a click lands: exact CSS coordinates or an accessibility element ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClickTarget {
    /// Pixel coordinates on the virtual screen.
    Point(Point),
    /// Accessibility element ref returned by [`A11yTree`] (e.g. `"e14"`).
    Ref(String),
}

/// Parameters of [`ControlAction::Click`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawClickAction", into = "RawClickAction")]
pub struct ClickAction {
    /// Pixel point or accessibility element ref.
    pub target: ClickTarget,
    /// Which mouse button to click.
    pub button: MouseButton,
}

/// Invalid [`ClickAction`] wire payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("click requires either `x` and `y` or a non-empty `ref`, not both")]
pub struct InvalidClickAction;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawClickAction {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    x: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    y: Option<u16>,
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    element_ref: Option<String>,
    #[serde(default)]
    button: MouseButton,
}

impl TryFrom<RawClickAction> for ClickAction {
    type Error = InvalidClickAction;

    fn try_from(raw: RawClickAction) -> Result<Self, Self::Error> {
        match (raw.x, raw.y, raw.element_ref) {
            (Some(x), Some(y), None) => Ok(Self {
                target: ClickTarget::Point(Point { x, y }),
                button: raw.button,
            }),
            (None, None, Some(element_ref)) if !element_ref.is_empty() => Ok(Self {
                target: ClickTarget::Ref(element_ref),
                button: raw.button,
            }),
            _ => Err(InvalidClickAction),
        }
    }
}

impl From<ClickAction> for RawClickAction {
    fn from(click: ClickAction) -> Self {
        match click.target {
            ClickTarget::Point(Point { x, y }) => Self {
                x: Some(x),
                y: Some(y),
                element_ref: None,
                button: click.button,
            },
            ClickTarget::Ref(element_ref) => Self {
                x: None,
                y: None,
                element_ref: Some(element_ref),
                button: click.button,
            },
        }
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
/// actions fail with `seat_in_human_mode` while a person drives.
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
    },
    /// Type text.
    Type {
        /// The text, as typed.
        text: String,
    },
    /// Press a key chord, such as `Ctrl+C` or `Enter`.
    Key {
        /// The chord.
        chord: String,
    },
    /// Read the active window's accessibility tree.
    A11yTree,
    /// List the open windows.
    Windows,
    /// Focus a window.
    FocusWindow {
        /// The window, as `Windows` lists it.
        window_id: String,
    },
    /// Open a page in the Seat's browser.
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
    /// An action ran.
    ActionPerformed {
        /// Who ran it.
        actor_id: String,
        /// What ran.
        action: ControlAction,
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
                "radius": 10,
                "accent": "#635BFF",
                "light": { "wallpaper": "#F6F9FC", "surface": "#FFFFFF" },
                "dark": { "wallpaper": "#0B1020", "surface": "#131929", "accent": "#818CF8" }
            },
            "resources": { "vcpus": 4, "memoryMb": 2048 },
            "egress": { "policy": "allowlist", "hosts": ["app.example.com", "*.internal.local"] },
            "profile": "finance-prod",
            "audio": true,
            "record": true
        }))
        .expect("parses");

        assert_eq!(spec.theme.mode(), ColorScheme::Light);
        assert_eq!(
            serde_json::from_value::<SeatSpec>(to_json(&spec)).expect("round-trips"),
            spec
        );

        // Updating with `"dark"` preserves both palettes and chrome layout.
        spec.theme.apply_update(Theme::Mode(ColorScheme::Dark));
        assert_eq!(spec.theme.mode(), ColorScheme::Dark);
        let config = match &spec.theme {
            Theme::Config(config) => Some(config),
            Theme::Mode(_) => None,
        }
        .expect("custom theme config remains intact");
        assert_eq!(config.radius, Some(CornerRadius::try_from(10).expect("ok")));
        assert!(config.dark.is_some());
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
                ControlAction::Click(ClickAction {
                    target: ClickTarget::Point(Point { x: 420, y: 180 }),
                    button: MouseButton::Left,
                }),
                json!({ "type": "click", "x": 420, "y": 180, "button": "left" }),
            ),
            (
                ControlAction::Click(ClickAction {
                    target: ClickTarget::Ref("e14".to_owned()),
                    button: MouseButton::Right,
                }),
                json!({ "type": "click", "ref": "e14", "button": "right" }),
            ),
            (
                ControlAction::Drag {
                    from: Point { x: 1, y: 2 },
                    to: Point { x: 3, y: 4 },
                },
                json!({ "type": "drag", "from": { "x": 1, "y": 2 }, "to": { "x": 3, "y": 4 } }),
            ),
            (ControlAction::A11yTree, json!({ "type": "a11y_tree" })),
            (
                ControlAction::FocusWindow {
                    window_id: "w1".to_owned(),
                },
                json!({ "type": "focus_window", "windowId": "w1" }),
            ),
            (
                ControlAction::Launch(Launch {
                    url: "https://example.com".to_owned(),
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
    fn click_defaults_to_the_left_button_for_both_targets() {
        let by_point: ControlAction =
            serde_json::from_value(json!({ "type": "click", "x": 1, "y": 2 })).expect("parses");
        assert_eq!(
            by_point,
            ControlAction::Click(ClickAction {
                target: ClickTarget::Point(Point { x: 1, y: 2 }),
                button: MouseButton::Left,
            })
        );
        let by_ref: ControlAction =
            serde_json::from_value(json!({ "type": "click", "ref": "e3" })).expect("parses");
        assert_eq!(
            by_ref,
            ControlAction::Click(ClickAction {
                target: ClickTarget::Ref("e3".to_owned()),
                button: MouseButton::Left,
            })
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
        ] {
            assert!(
                serde_json::from_value::<ControlAction>(wire.clone()).is_err(),
                "{wire}"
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
