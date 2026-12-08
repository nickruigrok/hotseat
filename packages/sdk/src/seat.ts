import type { Transport } from "./transport.ts";
import type {
  A11yTree,
  ClickOptions,
  ControlAction,
  LaunchTarget,
  SeatInfo,
  SeatMode,
  UpdateSeatOptions,
  ViewerToken,
  ViewerTokenOptions,
} from "./types.ts";

/** One Seat: an isolated desktop an agent drives and a person can take over. */
export class Seat {
  readonly #transport: Transport;
  readonly #path: string;
  /** The Seat as the host last described it. */
  info: SeatInfo;

  constructor(transport: Transport, info: SeatInfo) {
    this.#transport = transport;
    this.#path = `/v1/seats/${encodeURIComponent(info.id)}`;
    this.info = info;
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
    return await this.#transport.request(
      "POST",
      `${this.#path}/actions`,
      action
    );
  }

  /** Opens a URL inside the Seat's browser. */
  async launch(target: LaunchTarget): Promise<void> {
    await this.act({ type: "launch", url: target.url });
  }

  /** Captures the screen as PNG bytes. */
  async screenshot(): Promise<Uint8Array> {
    const response = await this.act({ type: "screenshot" });
    return new Uint8Array(await response.arrayBuffer());
  }

  /** Reads the active window's structured accessibility tree. */
  async a11yTree(): Promise<A11yTree> {
    return await this.#transport.json<A11yTree>(
      "POST",
      `${this.#path}/actions`,
      { type: "a11y_tree" }
    );
  }

  /** Clicks an accessibility element `{ ref }` or screen coordinates `{ x, y }`. */
  async click(options: ClickOptions): Promise<void> {
    if ("ref" in options) {
      await this.act(
        options.button === undefined
          ? { ref: options.ref, type: "click" }
          : { button: options.button, ref: options.ref, type: "click" }
      );
      return;
    }
    await this.act(
      options.button === undefined
        ? { type: "click", x: options.x, y: options.y }
        : { button: options.button, type: "click", x: options.x, y: options.y }
    );
  }

  /** Types text into the focused window. */
  async type(text: string): Promise<void> {
    await this.act({ text, type: "type" });
  }

  /** Presses a key chord, such as `Ctrl+C` or `Enter`. */
  async key(chord: string): Promise<void> {
    await this.act({ chord, type: "key" });
  }

  /** Hands the Seat to a person with the reason they should step in. */
  async requestHuman(reason: string): Promise<void> {
    await this.act({ reason, type: "request_human" });
  }

  /** Switches who drives the Seat. */
  async setMode(mode: SeatMode): Promise<void> {
    await this.#transport.request("POST", `${this.#path}/mode`, { mode });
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

  /** Hibernates the Seat to disk, freeing its memory. */
  async pause(): Promise<void> {
    await this.#transport.request("POST", `${this.#path}/pause`);
  }

  /** Wakes a paused Seat. */
  async resume(): Promise<void> {
    await this.#transport.request("POST", `${this.#path}/resume`);
  }

  /** Destroys the Seat and its disk. */
  async destroy(): Promise<void> {
    await this.#transport.request("DELETE", this.#path);
  }
}
