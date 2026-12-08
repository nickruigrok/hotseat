import type { StreamFrame } from "./types.ts";

/** Constrained Baseline, level 3.1: what any H.264 decoder can play. */
const FALLBACK_CODEC = "avc1.42001f";
const H264_CODEC = /^avc[13]\.[\da-f]{6}$/iu;
/**
 * Chunks the decoder may hold before the video counts as behind. Past it,
 * the queue is dropped and decoding starts over at a keyframe, so the
 * picture stays live instead of falling further behind.
 */
const MAX_DECODE_QUEUE = 4;

/**
 * Decodes a stream's H.264 access units (Annex B) with WebCodecs and draws
 * each picture over the whole canvas. One per connection: after
 * {@link close} it draws nothing more. Does nothing where the browser has
 * no `VideoDecoder`.
 */
export class VideoPlayer {
  readonly #canvas: HTMLCanvasElement;
  #codec = FALLBACK_CODEC;
  #decoder: VideoDecoder | null = null;
  #closed = false;

  constructor(canvas: HTMLCanvasElement) {
    this.#canvas = canvas;
  }

  /** Takes the codec from the stream's `config` frame, starting over. */
  configure(codec: string): void {
    this.#codec = H264_CODEC.test(codec) ? codec : FALLBACK_CODEC;
    this.#reset();
  }

  decode({
    h264,
    keyframe,
    tsUs,
  }: Extract<StreamFrame, { type: "video" }>): void {
    if ((this.#decoder?.decodeQueueSize ?? 0) >= MAX_DECODE_QUEUE) {
      this.#reset();
    }
    // Delta frames need the pictures before them: one joining mid-stream, or
    // after an error or falling behind, waits for the next keyframe.
    const decoder = keyframe ? this.#start() : this.#decoder;
    if (decoder?.state !== "configured") {
      return;
    }
    try {
      decoder.decode(
        new EncodedVideoChunk({
          data: h264,
          timestamp: Number(tsUs),
          type: keyframe ? "key" : "delta",
        })
      );
    } catch {
      this.#reset();
    }
  }

  close(): void {
    this.#closed = true;
    this.#reset();
  }

  /** The decoder, made and configured if there is no working one. */
  #start(): VideoDecoder | null {
    if (this.#decoder?.state === "configured") {
      return this.#decoder;
    }
    // The browser may have closed it, such as to reclaim its hardware.
    this.#reset();
    if (this.#closed || typeof VideoDecoder === "undefined") {
      return null;
    }
    const decoder = new VideoDecoder({
      error: () => {
        if (this.#decoder === decoder) {
          this.#decoder = null;
        }
      },
      output: (frame) => {
        this.#draw(decoder, frame);
      },
    });
    try {
      decoder.configure({
        codec: this.#codec,
        hardwareAcceleration: "prefer-hardware",
        optimizeForLatency: true,
      });
    } catch {
      decoder.close();
      return null;
    }
    this.#decoder = decoder;
    return decoder;
  }

  #draw(decoder: VideoDecoder, frame: VideoFrame): void {
    try {
      const canvas = this.#canvas;
      if (this.#decoder === decoder) {
        canvas
          .getContext("2d")
          ?.drawImage(frame, 0, 0, canvas.width, canvas.height);
      }
    } finally {
      frame.close();
    }
  }

  #reset(): void {
    const decoder = this.#decoder;
    this.#decoder = null;
    if (decoder?.state !== "closed") {
      decoder?.close();
    }
  }
}
