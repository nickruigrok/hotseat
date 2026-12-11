import type { Transport } from "./transport.ts";
import type {
  A11yTree,
  A11yTreeOptions,
  ClickOptions,
  ControlAction,
  FileWritten,
  LaunchTarget,
  Point,
  ScrollOptions,
  SeatEvent,
  SeatInfo,
  SeatMode,
  SetModeOptions,
  UpdateSeatOptions,
  ViewerToken,
  ViewerTokenOptions,
  WindowGuard,
  WindowInfo,
} from "./types.ts";

/** The WebSocket subprotocol of a Seat's events. */
const EVENTS_PROTOCOL = "hotseat.v1";
/** A viewer token rides along as this subprotocol, as browsers send no headers. */
const TOKEN_PROTOCOL_PREFIX = "hotseat.token.";

/** The API path of the Seat `id`. */
export const seatPath = (id: string): string =>
  `/v1/seats/${encodeURIComponent(id)}`;

/** The first control character, U+0000. */
const FIRST_CONTROL = 0x00;
/** The last C0 control character, U+001F. */
const LAST_C0_CONTROL = 0x1f;
/** DEL, U+007F, the one control character above the C0 range. */
const DELETE = 0x7f;

/** Whether `char` is an ASCII control character. */
const isControl = (char: string): boolean => {
  const code = char.codePointAt(0) ?? FIRST_CONTROL;
  return code <= LAST_C0_CONTROL || code === DELETE;
};

/**
 * Whether `segment` can name a file or folder under a Seat user's home, as
 * hotseat-proto's `file_path_segments` decides: not empty, not starting
 * with `.` (no hidden file, `.` or `..`), and without `\` or a control
 * character.
 */
const validSegment = (segment: string): boolean => {
  if (segment === "" || segment.startsWith(".")) {
    return false;
  }
  for (const char of segment) {
    if (char === "\\" || isControl(char)) {
      return false;
    }
  }
  return true;
};

/**
 * A file's path under a Seat user's home, each segment escaped. Checked
 * before it is escaped: an escaped `..` would still be a segment the URL
 * resolves, reaching past the home.
 */
const filePath = (path: string): string => {
  const segments = path.split("/");
  if (!segments.every(validSegment)) {
    throw new RangeError(
      "a file path is `/`-separated names, relative, with no empty name, no name starting with `.`, and no `\\` or control character"
    );
  }
  return segments.map(encodeURIComponent).join("/");
};

const encoder = new TextEncoder();

/** How `seat.connectEvents` listens. */
export interface ConnectEventsOptions {
  /** A viewer token to listen with; a new `observe` token when left out. */
  token?: string;
  /** Called once the events stop, with the WebSocket's close code and reason. */
  onClose?: (code: number, reason: string) => void;
}

/** A live listener on a Seat's events. */
export interface EventSubscription {
  /** Stops listening. */
  close: () => void;
}

/**
 * The files in a Seat user's home, readable and writable in any mode: a path
 * such as `Documents/report.pdf`, `Desktop/logo.png` or `notes.txt` is the
 * file Files shows there. Hidden files and folders, whose names start with
 * `.`, are never reached.
 */
export interface SeatFiles {
  /** Writes `data` to `path`, a relative path such as `Documents/q1.csv`; text is sent as UTF-8. */
  put: (
    path: string,
    data: Uint8Array<ArrayBuffer> | string
  ) => Promise<FileWritten>;
  /** Reads the file at `path`. */
  get: (path: string) => Promise<Uint8Array>;
}

/** One Seat: an isolated desktop an agent drives and a person can take over. */
export class Seat {
  readonly #transport: Transport;
  readonly #path: string;
  /** The Seat as the host last described it. */
  info: SeatInfo;
  /** Files moved in and out of the Seat. */
  readonly files: SeatFiles;

  constructor(transport: Transport, info: SeatInfo) {
    this.#transport = transport;
    this.#path = seatPath(info.id);
    this.info = info;
    this.files = {
      get: async (path) =>
        await transport.bytes("GET", `${this.#path}/files/${filePath(path)}`),
      put: async (path, data) => {
        const response = await transport.request(
          "PUT",
          `${this.#path}/files/${filePath(path)}`,
          { bytes: typeof data === "string" ? encoder.encode(data) : data }
        );
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- SAFETY: the host answers a file write with `{ path, bytes }`.
        return (await response.json()) as FileWritten;
      },
    };
  }

  get id(): string {
    return this.info.id;
  }

  /** Reads the Seat's current status and mode. */
  async refresh(): Promise<SeatInfo> {
    this.info = await this.#transport.json<SeatInfo>("GET", this.#path);
    return this.info;
  }

  /** Updates live Seat settings such as theme, desktop branding, or egress. */
  async update(options: UpdateSeatOptions): Promise<SeatInfo> {
    this.info = await this.#transport.json<SeatInfo>(
      "PATCH",
      this.#path,
      options
    );
    return this.info;
  }

  /** Runs an action and returns the host's answer. */
  async act(action: ControlAction): Promise<Response> {
    return await this.#transport.request("POST", `${this.#path}/actions`, {
      json: action,
    });
  }

  /** Runs an action that answers JSON shaped as `T`. */
  async #read<T>(action: ControlAction): Promise<T> {
    return await this.#transport.json<T>(
      "POST",
      `${this.#path}/actions`,
      action
    );
  }

  /** Captures the screen as image bytes (WebP, PNG or JPEG, as the Seat encodes it). */
  async screenshot(): Promise<Uint8Array> {
    return await this.#transport.bytes("POST", `${this.#path}/actions`, {
      type: "screenshot",
    });
  }

  /**
   * Clicks an accessibility element `{ ref }` from the last `a11yTree()`, or
   * screen coordinates `{ x, y }`. A ref no tree named fails with
   * `element_not_found`; one whose window has closed, with `stale_ref`. An
   * element outside its window's visible area is scrolled into view first,
   * or fails with `element_offscreen`.
   */
  async click(options: ClickOptions): Promise<void> {
    await this.act({ ...options, type: "click" });
  }

  /** Moves the pointer. */
  async move(to: Point): Promise<void> {
    await this.act({ type: "move", x: to.x, y: to.y });
  }

  /** Presses at `from` and releases at `to`. */
  async drag(from: Point, to: Point, guard: WindowGuard = {}): Promise<void> {
    await this.act({ ...guard, from, to, type: "drag" });
  }

  /** Scrolls by `dx`, `dy` pixels at a point. */
  async scroll(options: ScrollOptions): Promise<void> {
    await this.act({ ...options, type: "scroll" });
  }

  /** Types text into the focused window. */
  async type(text: string, guard: WindowGuard = {}): Promise<void> {
    await this.act({ ...guard, text, type: "type" });
  }

  /**
   * Types a secret, such as a password, into the focused window. The Seat
   * never logs it, and its events report it as `[REDACTED]`.
   */
  async typeSecret(secret: string, guard: WindowGuard = {}): Promise<void> {
    await this.act({ ...guard, secret, type: "type_secret" });
  }

  /** Presses a key chord, such as `Ctrl+C` or `Enter`. */
  async key(chord: string, guard: WindowGuard = {}): Promise<void> {
    await this.act({ ...guard, chord, type: "key" });
  }

  /** Waits `ms` milliseconds on the Seat, at most `MAX_WAIT_MS`, such as for a page to load. */
  async wait(ms: number): Promise<void> {
    await this.act({ ms, type: "wait" });
  }

  /**
   * Reads a window's accessibility tree, the focused one by default. Each
   * read numbers its elements afresh, and only the last read's refs click.
   */
  async a11yTree(options: A11yTreeOptions = {}): Promise<A11yTree> {
    return await this.#read<A11yTree>({ ...options, type: "a11y_tree" });
  }

  /** Runs one DevTools command in the Seat's browser and returns its result. */
  async cdp(
    method: string,
    params?: unknown,
    target?: string
  ): Promise<unknown> {
    const answer = await this.#read<{ result: unknown }>({
      method,
      type: "cdp",
      ...(params === undefined ? {} : { params }),
      ...(target === undefined ? {} : { target }),
    });
    return answer.result;
  }

  /** Lists the open windows, bottom to top. */
  async windows(): Promise<WindowInfo[]> {
    const answer = await this.#read<{ windows: WindowInfo[] }>({
      type: "windows",
    });
    return answer.windows;
  }

  /** Brings a window to the front and focuses it. */
  async focusWindow(windowId: string): Promise<void> {
    await this.act({ type: "focus_window", windowId });
  }

  /** Opens a page in the Seat's browser, or runs a program with its arguments. */
  async launch(target: LaunchTarget = {}): Promise<void> {
    await this.act({ ...target, type: "launch" });
  }

  /** Reads the Seat's clipboard text. */
  async clipboardGet(): Promise<string> {
    const answer = await this.#read<{ text: string }>({
      type: "clipboard_get",
    });
    return answer.text;
  }

  /** Replaces the Seat's clipboard text. */
  async clipboardSet(text: string): Promise<void> {
    await this.act({ text, type: "clipboard_set" });
  }

  /** Hands the Seat to a person with the reason they should step in. */
  async requestHuman(reason: string): Promise<void> {
    await this.act({ reason, type: "request_human" });
  }

  /** Switches who drives the Seat. */
  async setMode(
    mode: SeatMode,
    options: SetModeOptions = {}
  ): Promise<SeatInfo> {
    this.info = await this.#transport.json<SeatInfo>(
      "POST",
      `${this.#path}/mode`,
      { ...options, mode }
    );
    return this.info;
  }

  /** Mints a short-lived token for a viewer of this Seat alone. */
  async createViewerToken(
    options: ViewerTokenOptions = {}
  ): Promise<ViewerToken> {
    return await this.#transport.json<ViewerToken>(
      "POST",
      `${this.#path}/viewer-tokens`,
      options
    );
  }

  /** Downloads the recorded Seat's replay so far, as MP4 bytes. */
  async replay(): Promise<Uint8Array> {
    return await this.#transport.bytes("GET", `${this.#path}/replay`);
  }

  /**
   * The DevTools WebSocket address of the Seat's browser, for a client that
   * sends the API key as a bearer token, such as a CDP automation library.
   */
  cdpUrl(target?: string): string {
    const url = this.#transport.socketUrl(`${this.#path}/cdp`);
    return target === undefined
      ? url
      : `${url}?target=${encodeURIComponent(target)}`;
  }

  /** The WebSocket address of the Seat's events. */
  eventsUrl(): string {
    return this.#transport.socketUrl(`${this.#path}/events`);
  }

  /**
   * Listens to the Seat's events, resolving once the listener is open.
   * WebSockets carry no headers in a browser, so it listens with a viewer
   * token, minting an `observe` one unless given one.
   */
  async connectEvents(
    onEvent: (event: SeatEvent) => void,
    options: ConnectEventsOptions = {}
  ): Promise<EventSubscription> {
    const token = options.token ?? (await this.#observeToken());
    const socket = new WebSocket(this.eventsUrl(), [
      EVENTS_PROTOCOL,
      `${TOKEN_PROTOCOL_PREFIX}${token}`,
    ]);
    socket.addEventListener("message", (message: MessageEvent<unknown>) => {
      if (typeof message.data === "string") {
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- SAFETY: the host sends each event as a JSON SeatEvent, as hotseat-proto defines it.
        onEvent(JSON.parse(message.data) as SeatEvent);
      }
    });
    const opened = Promise.withResolvers<undefined>();
    const refused = () => {
      opened.reject(new Error("the Seat's events couldn't be opened"));
    };
    let open = false;
    socket.addEventListener(
      "open",
      () => {
        open = true;
        opened.resolve(undefined);
      },
      { once: true }
    );
    socket.addEventListener("error", refused, { once: true });
    // A socket that closes before it opens fails the call instead of
    // leaving it waiting; only a subscription the caller holds reports
    // its close.
    socket.addEventListener("close", (closed: CloseEvent) => {
      if (open) {
        options.onClose?.(closed.code, closed.reason);
      } else {
        refused();
      }
    });
    await opened.promise;
    return {
      close: () => {
        socket.close();
      },
    };
  }

  /** A new token to watch the Seat with. */
  async #observeToken(): Promise<string> {
    const minted = await this.createViewerToken({ mode: "observe" });
    return minted.token;
  }

  /** Hibernates the Seat to disk, freeing its memory. */
  async pause(): Promise<SeatInfo> {
    this.info = await this.#transport.json<SeatInfo>(
      "POST",
      `${this.#path}/pause`
    );
    return this.info;
  }

  /** Wakes a paused Seat. */
  async resume(): Promise<SeatInfo> {
    this.info = await this.#transport.json<SeatInfo>(
      "POST",
      `${this.#path}/resume`
    );
    return this.info;
  }

  /** Destroys the Seat and its disk. */
  async destroy(): Promise<void> {
    await this.#transport.request("DELETE", this.#path);
  }
}
