import type { Fill, Painter } from "./painter.ts";
import type { StreamFrame } from "./types.ts";

/** Constrained Baseline, level 3.1: what any H.264 decoder can play. */
const FALLBACK_CODEC = "avc1.42001f";
const H264_CODEC = /^avc[13]\.[\da-f]{6}$/iu;
/** The least time between two keyframe requests, in milliseconds. */
const KEYFRAME_REQUEST_INTERVAL = 1000;
/**
 * How long a tile waits on the video frames before it, in milliseconds,
 * before those the decoder still gave nothing for count as dropped.
 */
const DROPPED_AFTER = 200;
/**
 * Frames allowed in the decoder's queue before resetting to catch up at a
 * keyframe: absorbs normal 60 FPS bursts while bounding lag on slow decoders.
 */
const MAX_DECODE_QUEUE = 12;

export interface VideoOptions {
  /** Paints the pictures in line with the stream's tiles. */
  painter: Painter;
  /** The canvas the pictures cover. */
  canvas: HTMLCanvasElement;
  /** Asks the Seat for a keyframe, for a decoder that has nothing to go on. */
  requestKeyframe: () => void;
}

/** A frame sent to the decoder, waiting for its picture. */
interface Decoding {
  timestamp: number;
  fill: Fill;
  timer?: ReturnType<typeof setTimeout> | undefined;
}

/**
 * Decodes a stream's H.264 access units (Annex B) with WebCodecs and paints
 * each picture over the whole canvas, in line with the tiles. One per
 * connection: after {@link close} it paints nothing more. Does nothing
 * where the browser has no `VideoDecoder`.
 *
 * A decoder that falls behind ({@link MAX_DECODE_QUEUE}) resets and resumes
 * at a keyframe; one that fails starts over at a keyframe, asked of the Seat
 * at once, and decodes in software from then on, in case the hardware was
 * the fault.
 */
export class VideoPlayer {
  readonly #options: VideoOptions;
  #codec = FALLBACK_CODEC;
  #decoder: VideoDecoder | null = null;
  /** Frames sent to the decoder, oldest first. */
  #decoding: Decoding[] = [];
  #software = false;
  #requested: number | null = null;
  #closed = false;

  constructor(options: VideoOptions) {
    this.#options = options;
  }

  /** Takes the codec from the stream's `config` frame, starting over. */
  configure(codec: string): void {
    this.#codec = H264_CODEC.test(codec) ? codec : FALLBACK_CODEC;
    this.reset();
  }

  decode({
    h264,
    keyframe,
    tsUs,
  }: Extract<StreamFrame, { type: "video" }>): void {
    // A slow decoder (e.g. after software fallback) resets when its queue
    // backs up so the live picture never falls unboundedly behind.
    if (
      this.#decoder?.state === "configured" &&
      this.#decoder.decodeQueueSize >= MAX_DECODE_QUEUE
    ) {
      this.reset();
      if (!keyframe) {
        this.#requestKeyframe();
        return;
      }
    }
    // Delta frames need the pictures before them: one joining mid-stream, or
    // after an error, waits for the next keyframe, and asks for it.
    const decoder = keyframe ? this.#start() : this.#decoder;
    if (decoder?.state !== "configured") {
      this.#requestKeyframe();
      return;
    }
    const timestamp = Number(tsUs);
    try {
      decoder.decode(
        new EncodedVideoChunk({
          data: h264,
          timestamp,
          type: keyframe ? "key" : "delta",
        })
      );
    } catch {
      this.reset();
      this.#requestKeyframe();
      return;
    }
    this.#decoding.push({ fill: this.#options.painter.hold(), timestamp });
  }

  /**
   * Gives up, after {@link DROPPED_AFTER}, on the frames sent so far that
   * the decoder has given nothing for, as for a tile after them: a frame it
   * drops without a word must not hold up the tiles behind it. Not
   * `flush()`, after which the decoder takes only a keyframe, while the
   * stream's next video frame may well be a delta.
   */
  settle(): void {
    const last = this.#decoding.at(-1);
    if (!last || last.timer !== undefined) {
      return;
    }
    last.timer = setTimeout(() => {
      last.timer = undefined;
      const index = this.#decoding.indexOf(last);
      if (index === -1) {
        return;
      }
      for (const entry of this.#decoding.splice(0, index + 1)) {
        clearTimeout(entry.timer);
        entry.fill(null);
      }
    }, DROPPED_AFTER);
  }

  close(): void {
    this.#closed = true;
    this.reset();
  }

  /** The decoder, made and configured if there is no working one. */
  #start(): VideoDecoder | null {
    if (this.#decoder?.state === "configured") {
      return this.#decoder;
    }
    // The browser may have closed it, such as to reclaim its hardware.
    this.reset();
    if (this.#closed || typeof VideoDecoder === "undefined") {
      return null;
    }
    const decoder = new VideoDecoder({
      error: () => {
        if (this.#decoder === decoder) {
          this.#software = true;
          this.reset();
          this.#requestKeyframe();
        }
      },
      output: (frame) => {
        this.#output(decoder, frame);
      },
    });
    try {
      decoder.configure({
        codec: this.#codec,
        hardwareAcceleration: this.#software
          ? "prefer-software"
          : "no-preference",
        optimizeForLatency: true,
      });
    } catch {
      decoder.close();
      return null;
    }
    this.#decoder = decoder;
    return decoder;
  }

  /**
   * Fills the place of the frame `frame` decodes, and empties those of any
   * before it the decoder gave nothing for.
   */
  #output(decoder: VideoDecoder, frame: VideoFrame): void {
    const index =
      this.#decoder === decoder
        ? this.#decoding.findIndex(
            ({ timestamp }) => timestamp === frame.timestamp
          )
        : -1;
    if (index === -1) {
      frame.close();
      return;
    }
    const skipped = this.#decoding.splice(0, index + 1);
    const decoded = skipped.pop();
    clearTimeout(decoded?.timer);
    for (const entry of skipped) {
      clearTimeout(entry.timer);
      entry.fill(null);
    }
    const { canvas } = this.#options;
    decoded?.fill({
      close: () => {
        frame.close();
      },
      draw: (context) => {
        context.drawImage(frame, 0, 0, canvas.width, canvas.height);
      },
      whole: true,
    });
  }

  /** Notes that the caller already asked for a keyframe just now. */
  noteKeyframeRequest(): void {
    this.#requested = performance.now();
  }

  /** Asks for a keyframe, at most once a second. */
  #requestKeyframe(): void {
    const now = performance.now();
    if (
      this.#closed ||
      typeof VideoDecoder === "undefined" ||
      (this.#requested !== null &&
        now - this.#requested < KEYFRAME_REQUEST_INTERVAL)
    ) {
      return;
    }
    this.#requested = now;
    this.#options.requestKeyframe();
  }

  /**
   * Lets go of the decoder and the frames waiting on it; video starts again
   * at the next keyframe.
   */
  reset(): void {
    const decoder = this.#decoder;
    this.#decoder = null;
    if (decoder?.state !== "closed") {
      decoder?.close();
    }
    const decoding = this.#decoding;
    this.#decoding = [];
    for (const entry of decoding) {
      clearTimeout(entry.timer);
      entry.fill(null);
    }
  }
}
