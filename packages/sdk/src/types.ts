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

/** A built-in desktop wallpaper, drawn by the Seat at any size in light and dark. */
export type WallpaperPreset = "mist" | "mesh" | "dunes" | "arcs";

/**
 * The desktop's wallpaper: a built-in {@link WallpaperPreset}, or a custom
 * PNG or WebP image as a `data:image/png;base64,` or `data:image/webp;base64,`
 * URL of at most 512 KiB and 4096×4096 pixels.
 */
export type Wallpaper =
  | WallpaperPreset
  | `data:image/png;base64,${string}`
  | `data:image/webp;base64,${string}`;

/** Overrides applied for one {@link ColorScheme} (`light` or `dark`). */
export interface ThemePalette {
  /** Brand accent hex color (overrides `ThemeConfig.accent` for this scheme). */
  accent?: string;
  /** Desktop wallpaper (`"mist"` when unset). */
  wallpaper?: Wallpaper;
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
  /** Whether desktop and app animations are turned off. */
  reducedMotion?: boolean;
  /** When `true`, fields explicitly configured in this theme cannot be changed from Settings or desktop controls. */
  locked?: boolean;
  /** Window corner radius in pixels (`0`–`16`). */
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

/** CPU, memory and disk for a Seat. */
export interface Resources {
  vcpus: number;
  memoryMb: number;
  /**
   * Size of a microVM Seat's sparse data disk, in MiB; 16384 (16 GiB) when
   * left out. Applied when the disk is made: an existing profile keeps its
   * size.
   */
  diskMb?: number;
}

/**
 * Outbound network access, enforced on the host: none, any public host or
 * address, or only the listed hosts, wildcards and CIDRs. Loopback, private
 * networks, link-local, carrier-grade NAT and cloud metadata addresses stay
 * blocked whatever the policy.
 */
export type EgressPolicy =
  | { policy: "deny" }
  | { policy: "allow" }
  | { policy: "allowlist"; hosts: string[] };

/** A Seat's machine and desktop settings. Every field has a default. */
export interface SeatSpec {
  /** The image to boot; `hotseat/default`. */
  image: string;
  /** 1440 × 900 at 1x. */
  viewport: Viewport;
  /** Desktop theme, light/dark palettes, and chrome layout; `light`. */
  theme: Theme;
  /** 4 vCPUs, 2048 MiB memory, and 16384 MiB disk. */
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

/** Names the window that must have focus, so input never lands in another one. */
export interface WindowGuard {
  /**
   * The window, as `seat.windows()` lists it. When another window has focus
   * the action fails with `window_focus_mismatch` and sends no input.
   */
  expectedWindowId?: string;
}

/** How a click presses: once, or twice for a double click. */
export type ClickCount = 1 | 2;

/** How `seat.click` presses, besides where. */
export interface ClickPress extends WindowGuard {
  /** `left` when left out. */
  button?: MouseButton;
  /** `1` when left out; `2` double-clicks. */
  clicks?: ClickCount;
}

/**
 * Target accepted by `seat.click`: exact coordinates, or an accessibility
 * element `ref` from the last `seat.a11yTree()`.
 */
export type ClickOptions = ClickPress &
  ({ x: number; y: number } | { ref: string });

/** Where and how far `seat.scroll` scrolls. */
export interface ScrollOptions extends Point, WindowGuard {
  /** Horizontal distance in pixels. */
  dx: number;
  /** Vertical distance in pixels. */
  dy: number;
}

/** Which tree `seat.a11yTree()` reads. */
export interface A11yTreeOptions {
  /** The window, as `seat.windows()` lists it; the focused one by default. */
  windowId?: string;
  /** How many levels to read, `1` to `32`; `12` by default. */
  maxDepth?: number;
  /** Only elements of these roles, matched without regard to case. */
  roles?: string[];
}

/**
 * What `seat.launch` opens inside the Seat: a page in its browser (the
 * browser alone without a URL), or a program run directly with its
 * arguments, without a shell.
 */
export type LaunchTarget =
  | { url?: string }
  | { program: string; args?: string[] };

/** The longest `seat.wait`, in milliseconds. */
export const MAX_WAIT_MS = 10_000;

/** One agent action. Input actions fail with `seat_in_human_mode` while a person drives. */
export type ControlAction =
  | { type: "screenshot" }
  | ({ type: "click"; x: number; y: number } & ClickPress)
  | ({ type: "click"; ref: string } & ClickPress)
  | { type: "move"; x: number; y: number }
  | ({ type: "drag"; from: Point; to: Point } & WindowGuard)
  | ({ type: "scroll" } & ScrollOptions)
  | ({ type: "type"; text: string } & WindowGuard)
  /** Typed like `type`, but never logged and reported as `[REDACTED]`. */
  | ({ type: "type_secret"; secret: string } & WindowGuard)
  | ({ type: "key"; chord: string } & WindowGuard)
  /** Answers after `ms`, at most {@link MAX_WAIT_MS}. */
  | { type: "wait"; ms: number }
  | ({ type: "a11y_tree" } & A11yTreeOptions)
  | { type: "windows" }
  | { type: "focus_window"; windowId: string }
  | ({ type: "launch" } & LaunchTarget)
  | { type: "clipboard_get" }
  | { type: "clipboard_set"; text: string }
  | { type: "request_human"; reason: string }
  /** A DevTools command to a browser target (the first page by default); answers `{ result }`. */
  | { type: "cdp"; method: string; params?: unknown; target?: string };

/** One open window on the Seat's desktop. */
export interface WindowInfo {
  /** Its stable id, as `seat.focusWindow` takes it. */
  id: string;
  title: string;
  /** The app's id, such as `chromium`. */
  appId: string;
  /** Whether it has keyboard focus. */
  focused: boolean;
  /** Whether it is minimized to the taskbar. */
  minimized: boolean;
  /** Its frame's left edge. */
  x: number;
  /** Its frame's top edge. */
  y: number;
  width: number;
  height: number;
}

/** Something that happened on a Seat, as `seat.connectEvents` delivers it. */
export type SeatEvent =
  | { type: "status_changed"; status: SeatStatus }
  | {
      type: "mode_changed";
      from: SeatMode;
      to: SeatMode;
      actorId: string;
      /** What the person left for the agent on hand back. */
      note?: string;
    }
  /** An action ran; a secret in it reads `[REDACTED]`. */
  | { type: "action_performed"; actorId: string; action: ControlAction }
  /** A window opened, closed, was retitled, minimized or restored, or focus moved. */
  | { type: "window_changed"; windows: WindowInfo[] }
  | { type: "human_requested"; reason: string };

/** What `client.health()` answers. */
export interface Health {
  status: "ok";
  /** The driver the host runs Seats with, such as `libkrun`. */
  driver: string;
  /** How many Seats the host runs. */
  seats: number;
}

/** What `seat.setMode` records besides the mode. */
export interface SetModeOptions {
  /** Who switched it; `api` when left out. */
  actorId?: string;
  /** What the person leaves for the agent on hand back. */
  note?: string;
}

/** What `seat.files.put` answers. */
export interface FileWritten {
  /** The file's path under the Seat user's home. */
  path: string;
  /** How many bytes were written. */
  bytes: number;
}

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
