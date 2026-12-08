import { decodeFrame, encodeFrame } from "./frames.ts";
import type { SeatMode, StreamFrame, Viewport } from "./types.ts";
import { unreachable } from "./unreachable.ts";

/** The WebSocket subprotocol of a Seat's live stream. */
export const STREAM_PROTOCOL = "hotseat.v1";

/**
 * The viewer token travels as a second subprotocol, `hotseat.token.<token>`,
 * so it stays out of URLs and the access logs that record them.
 */
export const TOKEN_PROTOCOL_PREFIX = "hotseat.token.";

/** What a viewer knows about its Seat. Replaced, never changed, on update. */
export interface ViewerState {
  readonly connected: boolean;
  readonly mode: SeatMode;
  readonly muted: boolean;
  /** The Seat's screen, once the stream's first `config` frame arrives. */
  readonly viewport: Viewport | null;
}

/** A viewer's state before it connects. */
export const INITIAL_VIEWER_STATE: ViewerState = Object.freeze({
  connected: false,
  mode: "observe",
  // Browsers block audio that plays before the person interacts.
  muted: true,
  viewport: null,
});

export interface ConnectOptions {
  /** The Seat's stream URL, `wss://…/v1/seats/:id/stream`. */
  url: string;
  /** A viewer token for this Seat. */
  token: string;
  /** The canvas the Seat's screen is drawn on. */
  canvas: HTMLCanvasElement;
}

/**
 * Streams a Seat onto a `<canvas>` and asks for takeover. Unstyled and
 * framework-free: listen for `change` events and read {@link state}.
 */
export class HotseatViewer extends EventTarget {
  #state: ViewerState = INITIAL_VIEWER_STATE;
  #socket: WebSocket | null = null;
  #canvas: HTMLCanvasElement | null = null;

  get state(): ViewerState {
    return this.#state;
  }

  /** Connects to a Seat's stream, closing any earlier connection. */
  connect({ url, token, canvas }: ConnectOptions): void {
    this.close();
    this.#canvas = canvas;
    const socket = new WebSocket(url, [
      STREAM_PROTOCOL,
      `${TOKEN_PROTOCOL_PREFIX}${token}`,
    ]);
    socket.binaryType = "arraybuffer";
    socket.addEventListener("open", () => {
      if (this.#socket === socket) {
        this.#update({ connected: true });
      }
    });
    socket.addEventListener("close", () => {
      if (this.#socket === socket) {
        this.#update({ connected: false });
      }
    });
    socket.addEventListener("message", (event) => {
      if (this.#socket === socket) {
        this.#receive(event);
      }
    });
    this.#socket = socket;
  }

  /** Closes the connection. */
  close(): void {
    const socket = this.#socket;
    this.#socket = null;
    socket?.close();
    this.#canvas = null;
    this.#update({
      connected: false,
      mode: INITIAL_VIEWER_STATE.mode,
      viewport: null,
    });
  }

  /** Mutes or unmutes the Seat's audio. */
  setMuted(muted: boolean): void {
    this.#update({ muted });
  }

  /**
   * Asks the Seat to switch mode. The host takes the actor from the viewer
   * token and confirms with a `mode` frame, which updates {@link state}.
   */
  requestMode(mode: SeatMode, reason?: string): void {
    this.#send(
      reason === undefined
        ? { actorId: "", mode, type: "mode" }
        : { actorId: "", mode, reason, type: "mode" }
    );
  }

  /** Takes control from the agent. */
  takeOver(reason?: string): void {
    this.requestMode("human", reason);
  }

  /** Hands control back to the agent, with a note for it. */
  handBack({ note }: { note?: string } = {}): void {
    this.requestMode("agent", note);
  }

  /** Resizes the Seat's screen. */
  resize(viewport: Viewport): void {
    this.#send({ type: "resize", viewport });
  }

  #send(frame: StreamFrame): void {
    if (this.#socket?.readyState === WebSocket.OPEN) {
      this.#socket.send(encodeFrame(frame));
    }
  }

  #receive(event: MessageEvent): void {
    if (!(event.data instanceof ArrayBuffer)) {
      return;
    }
    let frame: StreamFrame;
    try {
      ({ frame } = decodeFrame(new Uint8Array(event.data)));
    } catch {
      // A frame this viewer can't read is skipped: the host may be newer.
      return;
    }
    this.#apply(frame);
  }

  #apply(frame: StreamFrame): void {
    const canvas = this.#canvas;
    switch (frame.type) {
      case "config": {
        const { viewport } = frame;
        if (canvas) {
          canvas.width = Math.round(viewport.width * viewport.dpr);
          canvas.height = Math.round(viewport.height * viewport.dpr);
        }
        this.#update({ mode: frame.mode, viewport });
        break;
      }
      case "mode": {
        this.#update({ mode: frame.mode });
        break;
      }
      case "tile": {
        void this.#drawTile(frame);
        break;
      }
      case "cursor": {
        if (canvas && frame.image.kind === "css") {
          canvas.style.cursor = frame.image.name;
        }
        break;
      }
      case "video":
      case "audio":
      case "clipboard": {
        // Decoded from milestone M1.
        break;
      }
      case "input":
      case "resize": {
        // Only viewers send these.
        break;
      }
      default: {
        unreachable(frame);
      }
    }
  }

  async #drawTile(
    frame: Extract<StreamFrame, { type: "tile" }>
  ): Promise<void> {
    const socket = this.#socket;
    const canvas = this.#canvas;
    const context = canvas?.getContext("2d");
    if (!context) {
      return;
    }
    const image = new Blob([new Uint8Array(frame.webp)], {
      type: "image/webp",
    });
    try {
      const bitmap = await createImageBitmap(image);
      try {
        if (this.#socket === socket && this.#canvas === canvas) {
          context.drawImage(bitmap, frame.x, frame.y);
        }
      } finally {
        bitmap.close();
      }
    } catch {
      // An undecodable tile is skipped; the next tile repaints its area.
    }
  }

  #update(change: Partial<ViewerState>): void {
    const previous = this.#state;
    const next = { ...previous, ...change };
    const unchanged =
      next.connected === previous.connected &&
      next.mode === previous.mode &&
      next.muted === previous.muted &&
      next.viewport === previous.viewport;
    if (unchanged) {
      return;
    }
    this.#state = Object.freeze(next);
    this.dispatchEvent(new Event("change"));
  }
}
