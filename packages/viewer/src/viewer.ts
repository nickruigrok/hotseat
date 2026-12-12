import { AudioPlayer } from "./audio-player.ts";
import { SeatClipboardEvent } from "./clipboard-event.ts";
import { cursorStyle } from "./cursor.ts";
import { SeatFileDownloadEvent } from "./file-download-event.ts";
import {
  decodeFrame,
  encodeFrame,
  isTimeZoneName,
  MAX_TIME_ZONE_OFFSET_MINUTES,
} from "./frames.ts";
import { forwardInput, seatPoint } from "./input.ts";
import { Painter } from "./painter.ts";
import type { Fill } from "./painter.ts";
import { watchSize } from "./resize.ts";
import type { Size } from "./resize.ts";
import {
  blobOf,
  copyToPage,
  filesUrl,
  forwardTransfers,
  saveFile,
} from "./transfer.ts";
import type { SeatMode, StreamFrame, Viewport } from "./types.ts";
import { unreachable } from "./unreachable.ts";
import { VideoPlayer } from "./video-decoder.ts";

/** The WebSocket subprotocol of a Seat's live stream. */
export const STREAM_PROTOCOL = "hotseat.v1";

/**
 * The viewer token travels as a second subprotocol, `hotseat.token.<token>`,
 * so it stays out of URLs and the access logs that record them.
 */
export const TOKEN_PROTOCOL_PREFIX = "hotseat.token.";

/** The MIME type of text a viewer copies to the Seat. */
const TEXT_MIME = "text/plain;charset=utf-8";

/**
 * The largest screen dimensions the Seat's H.264 encoder handles (long × short
 * side, in either orientation, in the pixels the Seat draws), and the highest
 * pixel ratio the compositor accepts. Larger stages scale down proportionally
 * so video encoding and recordings stay active while keeping the stage's
 * aspect ratio.
 */
const MAX_VIDEO_LONG_SIDE = 3840;
const MAX_VIDEO_SHORT_SIDE = 2160;
const MAX_DPR = 4;
/** The lowest pixel ratio the Seat draws at 2x for, as the compositor does. */
const HIDPI_DPR = 1.5;

/**
 * The largest canvas side, in pixels, a `config` frame may ask for: what
 * browsers allow, so a Seat can't make the page allocate more.
 */
const MAX_CANVAS_PIXELS = 16_384;

/** What a viewer knows about its Seat. Replaced, never changed, on update. */
export interface ViewerState {
  /**
   * Why the host closed the stream, once it has: empty when it gave no
   * reason, `null` while connected or after {@link HotseatViewer.close}.
   */
  readonly closeReason: string | null;
  readonly connected: boolean;
  readonly mode: SeatMode;
  readonly muted: boolean;
  /** The Seat's screen, once the stream's first `config` frame arrives. */
  readonly viewport: Viewport | null;
}

/** A viewer's state before it connects. */
export const INITIAL_VIEWER_STATE: ViewerState = Object.freeze({
  closeReason: null,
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
  /**
   * The canvas the Seat's screen is drawn on. While a person drives the
   * Seat, its pointer and keyboard input go to the Seat, files dropped on
   * it or pasted are uploaded to the Seat, and the Seat's screen follows
   * its CSS size.
   */
  canvas: HTMLCanvasElement;
  /**
   * The element whose CSS size the Seat's screen follows in place of the
   * canvas's, such as a stage the page fits the canvas into.
   */
  resizeTarget?: Element;
  /**
   * Keeps this viewer read-only even while another human drives the Seat:
   * blocks input, clipboard writes, automatic downloads, and screen resizes.
   * Defaults to `true` when the viewer token's payload has `mode: "observe"`.
   */
  readOnly?: boolean;
  /**
   * Where the page serves the audio worklet's module, for a page whose
   * Content Security Policy allows no `blob:` scripts, such as the host's
   * `/viewer/audio-worklet.js`. Without it, the worklet loads from a
   * `blob:` URL of its code, which ships inside the package.
   */
  audioWorkletUrl?: string;
}

/** Everything one connection holds, released together on close. */
interface Connection {
  readonly socket: WebSocket;
  readonly canvas: HTMLCanvasElement;
  readonly painter: Painter;
  readonly video: VideoPlayer;
  readonly audio: AudioPlayer;
  /** The Seat's files URL, and the token that moves files. */
  readonly files: string;
  readonly token: string;
  /** Aborts every listener, observer and timer of the connection. */
  readonly listeners: AbortController;
  /** Forgets the keys and buttons a person holds, once they stop driving. */
  readonly forgetInput: () => void;
  /** Whether this viewer token/connection is allowed to drive the Seat. */
  readonly canDrive: boolean;
  /** Whether the Seat's screen follows the canvas's own CSS size. */
  readonly sizedByCanvas: boolean;
  /** The settled CSS size the Seat's screen follows. */
  size: Size | null;
  /**
   * The screen last asked of the Seat for {@link size}, so a host that
   * clamps it, or another viewer's size, doesn't make this one ask again.
   */
  asked: Viewport | null;
}

/**
 * The mode a viewer token's payload names, if it is a standard base64url
 * payload. The host enforces the token; this only keeps read-only viewers
 * from performing driver-only browser actions.
 */
export const tokenMode = (token: string): unknown => {
  try {
    const [payload = ""] = token.split(".");
    const json: unknown = JSON.parse(
      atob(payload.replaceAll("-", "+").replaceAll("_", "/"))
    );
    return typeof json === "object" && json !== null && "mode" in json
      ? json.mode
      : undefined;
  } catch {
    return undefined;
  }
};

const validDpr = (dpr: number): number =>
  Number.isFinite(dpr) && dpr > 0 ? Math.min(dpr, MAX_DPR) : 1;

/** A canvas side in pixels for a side of the Seat's screen. */
const canvasPixels = (css: number, dpr: number): number => {
  const pixels = Math.round(css * dpr);
  return Number.isFinite(pixels)
    ? Math.min(Math.max(pixels, 0), MAX_CANVAS_PIXELS)
    : 0;
};

/**
 * The person's time zone, as their browser has it, for the Seat to show
 * their local time: its name when it is a zone's, and its offset now.
 */
const localTimeZone = (): StreamFrame => {
  const { timeZone } = new Intl.DateTimeFormat().resolvedOptions();
  const offset = -new Date().getTimezoneOffset() || 0;
  return {
    name: isTimeZoneName(timeZone) ? timeZone : "",
    offsetMinutes: Math.max(
      -MAX_TIME_ZONE_OFFSET_MINUTES,
      Math.min(MAX_TIME_ZONE_OFFSET_MINUTES, Math.round(offset))
    ),
    type: "time_zone",
  };
};

/**
 * Decodes a tile beside the others and fills its place in line, for the
 * painter to paint after the frames before it.
 */
const decodeTile = async (
  frame: Extract<StreamFrame, { type: "tile" }>,
  fill: Fill
): Promise<void> => {
  let bitmap: ImageBitmap;
  try {
    // Tiles are opaque screen pixels, drawn as they are.
    bitmap = await createImageBitmap(blobOf(frame.webp, "image/webp"), {
      colorSpaceConversion: "none",
      premultiplyAlpha: "none",
    });
  } catch {
    // An undecodable tile is skipped; the next tile repaints its area.
    fill(null);
    return;
  }
  fill({
    close: () => {
      bitmap.close();
    },
    draw: (context) => {
      // Tiles are in the canvas's own pixels, the Seat's screen at its
      // density, so each lands pixel for pixel.
      context.drawImage(bitmap, frame.x, frame.y);
    },
    whole: false,
  });
};

/** Releases what a connection holds. */
const release = (connection: Connection): void => {
  connection.listeners.abort();
  connection.socket.close();
  connection.video.close();
  connection.painter.clear();
  connection.audio.close();
  connection.canvas.style.cursor = "";
};

/**
 * Streams a Seat onto a `<canvas>` and asks for takeover. Unstyled and
 * framework-free: listen for `change` events and read {@link state}, for
 * `clipboard` events ({@link SeatClipboardEvent}), and for `filedownload`
 * events ({@link SeatFileDownloadEvent}).
 *
 * While a person drives, the clipboard goes both ways on its own: what an
 * app on the Seat copies lands on the page's clipboard while the page has
 * focus, and what the person pastes into the canvas pastes on the Seat.
 */
export class HotseatViewer extends EventTarget {
  #state: ViewerState = INITIAL_VIEWER_STATE;
  #connection: Connection | null = null;

  get state(): ViewerState {
    return this.#state;
  }

  /** Connects to a Seat's stream, closing any earlier connection. */
  connect({
    url,
    token,
    canvas,
    readOnly,
    resizeTarget = canvas,
    audioWorkletUrl,
  }: ConnectOptions): void {
    this.close();
    const canDrive = !(readOnly ?? tokenMode(token) === "observe");
    const socket = new WebSocket(url, [
      STREAM_PROTOCOL,
      `${TOKEN_PROTOCOL_PREFIX}${token}`,
    ]);
    socket.binaryType = "arraybuffer";
    const listeners = new AbortController();
    const { signal } = listeners;
    // What this connection sends, it sends only while it is the viewer's.
    const current = (): boolean =>
      !signal.aborted && this.#connection?.listeners === listeners;
    const driving = (): boolean => current() && this.#driving();
    const input = forwardInput(canvas, {
      driving,
      send: (event) => {
        this.#send({ event, type: "input" });
      },
      signal,
      viewport: () => this.#state.viewport,
    });
    const files = filesUrl(url);
    forwardTransfers(canvas, {
      controlHeld: input.controlHeld,
      driving,
      files,
      lastPoint: input.lastPoint,
      seatPoint: (event) => seatPoint(canvas, this.#state.viewport, event),
      send: (frame) => {
        if (current()) {
          // A drop or paste lands where the pointer last moved.
          input.flush();
          this.#send(frame);
        }
      },
      shiftHeld: input.shiftHeld,
      signal,
      token,
    });
    const painter = new Painter(canvas);
    const page = canvas.ownerDocument;
    const connection: Connection = {
      asked: null,
      audio: new AudioPlayer(audioWorkletUrl),
      canDrive,
      canvas,
      files,
      forgetInput: input.forget,
      listeners,
      painter,
      size: null,
      sizedByCanvas: resizeTarget === canvas,
      socket,
      token,
      video: new VideoPlayer({
        canvas,
        painter,
        requestKeyframe: () => {
          if (current()) {
            this.#send({ type: "request_keyframe" });
          }
        },
      }),
    };
    this.#connection = connection;

    socket.addEventListener(
      "open",
      () => {
        this.#update({ closeReason: null, connected: true });
        this.#send(localTimeZone());
        this.#send({ active: !page.hidden, type: "watch" });
      },
      { signal }
    );
    socket.addEventListener(
      "close",
      (event) => {
        // The host went away: the page gets its canvas and input back.
        this.#connection = null;
        release(connection);
        this.#update({ closeReason: event.reason.trim(), connected: false });
      },
      { signal }
    );
    socket.addEventListener(
      "message",
      (event) => {
        this.#receive(connection, event);
      },
      { signal }
    );
    // A hidden page shows nothing: its pictures go, and the decoder that
    // makes them, until it shows again. Watching again brings the whole screen.
    page.addEventListener(
      "visibilitychange",
      () => {
        if (page.hidden) {
          connection.video.reset();
          connection.painter.clear();
        } else {
          connection.video.noteKeyframeRequest();
        }
        if (current()) {
          this.#send({ active: !page.hidden, type: "watch" });
        }
      },
      { signal }
    );
    watchSize(
      resizeTarget,
      (size) => {
        connection.size = size;
        connection.asked = null;
        this.#fitSeat(connection);
      },
      signal
    );
    if (!this.#state.muted) {
      connection.audio.setMuted(false);
    }
  }

  /** Closes the connection. */
  close(): void {
    const connection = this.#connection;
    this.#connection = null;
    if (connection) {
      release(connection);
    }
    this.#update({
      closeReason: null,
      connected: false,
      mode: INITIAL_VIEWER_STATE.mode,
      viewport: null,
    });
  }

  /**
   * Mutes or unmutes the Seat's audio. Browsers play sound only after a
   * person interacts with the page, so unmute from a click or key handler.
   */
  setMuted(muted: boolean): void {
    this.#connection?.audio.setMuted(muted);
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

  /**
   * Puts text, or bytes of `mime` such as a PNG image, on the Seat's
   * clipboard. Throws a `ProtocolError` for data over the stream's frame
   * limit.
   */
  sendClipboard(data: string | Uint8Array, mime = TEXT_MIME): void {
    this.#send({
      data: typeof data === "string" ? new TextEncoder().encode(data) : data,
      mime,
      type: "clipboard",
    });
  }

  /**
   * Saves the file at `path` in the Seat user's home to the person's
   * computer. Rejects when not connected or the host refuses the file.
   */
  async downloadFile(path: string): Promise<void> {
    const connection = this.#connection;
    if (!connection) {
      throw new Error("the viewer is not connected");
    }
    await saveFile(connection.files, connection.token, path);
  }

  #driving(): boolean {
    return (
      this.#state.connected &&
      this.#state.mode === "human" &&
      (this.#connection?.canDrive ?? false)
    );
  }

  #send(frame: StreamFrame): void {
    const socket = this.#connection?.socket;
    if (socket?.readyState === WebSocket.OPEN) {
      socket.send(encodeFrame(frame));
    }
  }

  #receive(connection: Connection, event: MessageEvent): void {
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
    this.#apply(connection, frame);
  }

  #apply(connection: Connection, frame: StreamFrame): void {
    const { canvas } = connection;
    switch (frame.type) {
      case "config": {
        this.#configure(connection, frame);
        break;
      }
      case "mode": {
        this.#update({ mode: frame.mode });
        break;
      }
      case "tile": {
        if (!canvas.ownerDocument.hidden) {
          void decodeTile(frame, connection.painter.hold());
          connection.video.settle();
        }
        break;
      }
      case "video": {
        if (!canvas.ownerDocument.hidden) {
          connection.video.decode(frame);
        }
        break;
      }
      case "audio": {
        connection.audio.decode(frame);
        break;
      }
      case "cursor": {
        const next = cursorStyle(frame);
        if (canvas.style.cursor !== next) {
          canvas.style.cursor = next;
        }
        break;
      }
      case "clipboard": {
        this.dispatchEvent(new SeatClipboardEvent(frame.mime, frame.data));
        if (this.#driving() && canvas.ownerDocument.hasFocus()) {
          copyToPage(frame.mime, frame.data);
        }
        break;
      }
      case "file_download": {
        this.#onFileDownload(frame.path);
        break;
      }
      case "input":
      case "resize":
      case "file_drop":
      case "request_keyframe":
      case "time_zone":
      case "watch": {
        // Only viewers send these.
        break;
      }
      default: {
        unreachable(frame);
      }
    }
  }

  /** Takes the Seat's screen, codecs and mode from a `config` frame. */
  #configure(
    connection: Connection,
    frame: Extract<StreamFrame, { type: "config" }>
  ): void {
    const { canvas, size } = connection;
    const { viewport } = frame;
    const width = canvasPixels(viewport.width, viewport.dpr);
    const height = canvasPixels(viewport.height, viewport.dpr);
    const resized = width !== canvas.width || height !== canvas.height;
    const unstyled =
      connection.sizedByCanvas &&
      size?.width === canvas.width &&
      size.height === canvas.height;
    if (unstyled && resized) {
      // An unstyled canvas's CSS size follows its pixels: wait for the
      // size it lays out at next, rather than fit the Seat to the old one.
      connection.size = null;
    }
    // Sizing a canvas blanks it, even to the size it has: a reconnect to the
    // same screen keeps showing it meanwhile, and a new size shows the old
    // picture stretched until the new one paints.
    if (resized) {
      connection.painter.resize(width, height);
    }
    // What was decoded for the screen before is for another size.
    connection.painter.clear();
    connection.video.configure(frame.videoCodec);
    this.#update({ mode: frame.mode, viewport });
    this.#fitSeat(connection);
  }

  #onFileDownload(path: string): void {
    if (!this.#driving()) {
      return;
    }
    const download = new SeatFileDownloadEvent(path);
    if (this.dispatchEvent(download)) {
      this.downloadFile(path).catch(() => {
        // The file went before it could be fetched: nothing to save.
      });
    }
  }

  /** Resizes the Seat to the canvas's CSS size, if it differs. */
  #fitSeat(connection: Connection): void {
    const { canDrive, canvas, size } = connection;
    const seat = this.#state.viewport;
    if (!canDrive || !seat || !size) {
      return;
    }
    const dpr = validDpr(globalThis.devicePixelRatio);
    // An unstyled canvas takes its CSS size from its pixels: following that
    // would grow the Seat with every resize on a high-density screen. The
    // one step from a Seat at 1x to the screen's density still goes ahead.
    const followsPixels =
      connection.sizedByCanvas &&
      size.width === canvas.width &&
      size.height === canvas.height;
    const sharper = seat.dpr === 1 && dpr > 1;
    if (followsPixels && !sharper) {
      return;
    }
    // Whole pixels within the stage, scaled down proportionally only when
    // the pixels the Seat draws, 2 a CSS pixel on a high-density screen,
    // would pass H.264's 3840x2160 envelope: video and recordings stay on,
    // and a large Retina stage stays sharp at 2x rather than fall to 1x.
    const rawW = Math.floor(size.width);
    const rawH = Math.floor(size.height);
    if (rawW <= 0 || rawH <= 0) {
      return;
    }
    const scale = dpr >= HIDPI_DPR ? 2 : 1;
    const maxW = rawW >= rawH ? MAX_VIDEO_LONG_SIDE : MAX_VIDEO_SHORT_SIDE;
    const maxH = rawW >= rawH ? MAX_VIDEO_SHORT_SIDE : MAX_VIDEO_LONG_SIDE;
    const maxLogicalW = Math.floor(maxW / scale);
    const maxLogicalH = Math.floor(maxH / scale);
    const shrink = Math.min(1, maxLogicalW / rawW, maxLogicalH / rawH);
    const width = Math.max(1, Math.floor(rawW * shrink));
    const height = Math.max(1, Math.floor(rawH * shrink));
    // The wire carries dpr as an f32, so the Seat's dpr is rounded to one.
    const same = (viewport: Viewport | null): boolean =>
      width === viewport?.width &&
      height === viewport.height &&
      Math.fround(dpr) === Math.fround(viewport.dpr);
    if (!same(seat) && !same(connection.asked)) {
      connection.asked = { dpr, height, width };
      this.resize(connection.asked);
    }
  }

  #update(change: Partial<ViewerState>): void {
    const previous = this.#state;
    const next = { ...previous, ...change };
    const unchanged =
      next.closeReason === previous.closeReason &&
      next.connected === previous.connected &&
      next.mode === previous.mode &&
      next.muted === previous.muted &&
      next.viewport === previous.viewport;
    if (unchanged) {
      return;
    }
    this.#state = Object.freeze(next);
    if (previous.mode === "human" && next.mode !== "human") {
      this.#connection?.forgetInput();
    }
    this.dispatchEvent(new Event("change"));
  }
}
