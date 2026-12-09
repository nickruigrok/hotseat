/**
 * The Seat API's JSON types, as `hotseat-proto`
 * (crates/hotseat-proto/src/seat.rs) defines them.
 */

/** Who drives a Seat. */
export type SeatMode = "agent" | "human" | "observe";

/** Where a Seat is in its lifecycle. */
export type SeatStatus = "starting" | "running" | "paused" | "stopped";

/** Light or dark color scheme. Also syncs Chromium's `prefers-color-scheme`. */
export type ColorScheme = "light" | "dark";

/** How windows and chrome appear on the Seat's desktop. */
export type WindowChrome = "windowed" | "borderless";

/** Where the taskbar sits on the Seat's desktop. */
export type TaskbarPosition = "bottom" | "top" | "hidden";

/** Where minimize, maximize and close buttons sit on window titlebars. */
export type WindowControlsPosition = "right" | "left" | "hidden";

/** A mouse button. */
export type MouseButton = "left" | "middle" | "right";

/** Color overrides applied for one {@link ColorScheme} (`light` or `dark`). */
export interface ThemePalette {
  /** Brand accent hex color (overrides `ThemeConfig.accent` for this scheme). */
  accent?: string;
  /** Desktop backdrop hex color (e.g. `#F6F9FC`). */
  wallpaper?: string;
  /** Titlebar and taskbar surface hex color. */
  surface?: string;
  /** Hairline border hex color. */
  border?: string;
  /** Primary text hex color. */
  text?: string;
}

/**
 * Full desktop theme and chrome configuration, switchable live.
 * Every field is optional; unspecified colors inherit neutral light/dark defaults.
 */
export interface ThemeConfig {
  /** Active color scheme (`light` or `dark`). */
  mode?: ColorScheme;
  /** `windowed` (titlebars + taskbar) or `borderless` (single full-bleed app). */
  chrome?: WindowChrome;
  /** Taskbar placement (`bottom`, `top`, or `hidden`). */
  taskbar?: TaskbarPosition;
  /** Window control placement (`right`, `left`, or `hidden`). */
  windowControls?: WindowControlsPosition;
  /** Whether the taskbar shows the agent/human/observe mode dot. */
  modeIndicator?: boolean;
  /** Whether the taskbar shows the clock. */
  clock?: boolean;
  /** Window top corner radius in pixels (`0`–`16`). */
  radius?: number;
  /** Optional bounded PNG/SVG data URL or asset path for the taskbar launcher button. */
  launcherIcon?: string;
  /** Optional custom `.ttf`/`.otf` font path or name for shell labels. */
  font?: string;
  /** Shared brand accent hex color (overridable inside `light` / `dark`). */
  accent?: string;
  /** Color overrides applied when `mode` is `light`. */
  light?: ThemePalette;
  /** Color overrides applied when `mode` is `dark`. */
  dark?: ThemePalette;
}

/**
 * The Seat's desktop theme: `"light"` / `"dark"` shorthand, or a full
 * {@link ThemeConfig} with light/dark palettes and chrome layout.
 * Passing `"light"` or `"dark"` to `seat.update()` flips only the active mode
 * while preserving configured palettes and layout.
 */
export type Theme = ColorScheme | ThemeConfig;

/** The Seat's virtual screen, in CSS pixels. */
export interface Viewport {
  width: number;
  height: number;
  /** Device pixel ratio; 1 when left out. */
  dpr?: number;
}

/** CPU and memory for a Seat. */
export interface Resources {
  vcpus: number;
  memoryMb: number;
}

/**
 * Outbound network access, enforced on the host. Cloud metadata addresses
 * and the host's loopback stay blocked either way.
 */
export type EgressPolicy =
  | { policy: "deny" }
  | { policy: "allowlist"; hosts: string[] };

/** A Seat's machine and desktop settings. Every field has a default. */
export interface SeatSpec {
  /** The image to boot; `hotseat/default`. */
  image: string;
  /** 1440 × 900 at 1x. */
  viewport: Viewport;
  /** Desktop theme, light/dark palettes, and chrome layout; `light`. */
  theme: Theme;
  /** 2 vCPUs and 1024 MiB. */
  resources: Resources;
  /** `deny`. */
  egress: EgressPolicy;
  /** Optional persistent `/home/seat` profile name; omitted uses an ephemeral overlay. */
  profile?: string;
  /** Stream the Seat's speaker to viewers; off. */
  audio: boolean;
  /** Record an MP4 replay; off. */
  record: boolean;
}

/** What `seats.create` takes: any of a {@link SeatSpec}'s settings. */
export type CreateSeatOptions = Partial<SeatSpec>;

/** Live settings accepted by `seat.update` (`PATCH /v1/seats/:id`). */
export interface UpdateSeatOptions {
  /** Flip light/dark mode (`"light"` / `"dark"`) or replace the theme config live. */
  theme?: Theme;
  /** Update host-enforced egress rules live. */
  egress?: EgressPolicy;
}

/** A Seat as the host describes it. */
export interface SeatInfo {
  id: string;
  status: SeatStatus;
  mode: SeatMode;
  spec: SeatSpec;
}

/** A point on the Seat's screen, in CSS pixels. */
export interface Point {
  x: number;
  y: number;
}

/** Bounding box of an accessibility element in CSS pixels. */
export interface A11yBounds {
  x: number;
  y: number;
  width: number;
  height: number;
}

/** One node from the active window's accessibility tree. */
export interface A11yNode {
  /** Snapshot-scoped handle passed to `seat.click({ ref })` (e.g. `"e14"`). */
  ref: string;
  /** Accessible role (e.g. `"button"`, `"textbox"`, `"link"`). */
  role: string;
  /** Accessible label or name. */
  name: string;
  /** Bounding box, when exposed by the application. */
  bounds?: A11yBounds;
  /** Child accessibility nodes. */
  children?: A11yNode[];
}

/** Snapshot returned by `seat.a11yTree()`. */
export interface A11yTree {
  /** Window this accessibility tree belongs to (matches `windows` / `focus_window`). */
  windowId: string;
  /** Root accessibility nodes for the inspected window. */
  nodes: A11yNode[];
}

/** Target accepted by `seat.click`: exact coordinates or an accessibility element `ref`. */
export type ClickOptions =
  | { x: number; y: number; button?: MouseButton }
  | { ref: string; button?: MouseButton };

/** What `seat.launch` opens inside the Seat. */
export interface LaunchTarget {
  /** Page URL to open in the Seat's browser. */
  url: string;
}

/** One agent action. Input actions fail with `seat_in_human_mode` while a person drives. */
export type ControlAction =
  | { type: "screenshot" }
  | { type: "click"; x: number; y: number; button?: MouseButton }
  | { type: "click"; ref: string; button?: MouseButton }
  | { type: "move"; x: number; y: number }
  | { type: "drag"; from: Point; to: Point }
  | { type: "scroll"; x: number; y: number; dx: number; dy: number }
  | { type: "type"; text: string }
  | { type: "key"; chord: string }
  | { type: "a11y_tree" }
  | { type: "windows" }
  | { type: "focus_window"; windowId: string }
  | { type: "launch"; url: string }
  | { type: "clipboard_get" }
  | { type: "clipboard_set"; text: string }
  | { type: "request_human"; reason: string }
  /** A DevTools command to a browser target (the first page by default); answers `{ result }`. */
  | { type: "cdp"; method: string; params?: unknown; target?: string };

/** A short-lived token that lets one viewer watch, or drive, one Seat. */
export interface ViewerToken {
  token: string;
  /** The Seat's stream URL, for `@hotseat/viewer` or `@hotseat/react`. */
  streamUrl: string;
  /** When the token expires, in seconds since the Unix epoch. */
  expiresAt: number;
}

/** What a viewer token allows: watching, or taking over too. */
export interface ViewerTokenOptions {
  /** How long the token lasts. */
  ttlSeconds?: number;
  /** `observe` to watch only, `human` to allow takeover; `observe`. */
  mode?: "observe" | "human";
}
