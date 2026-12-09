import type { FakeChunk } from "./fake-chunk.ts";

interface DecoderInit {
  output: (frame: unknown) => void;
  error: (error: Error) => void;
}

/** A WebCodecs `VideoDecoder` or `AudioDecoder`. */
export class FakeDecoder {
  static readonly made: FakeDecoder[] = [];

  readonly chunks: FakeChunk[] = [];
  config: unknown = null;
  /** Chunks waiting to decode; a test sets it to make the decoder fall behind. */
  decodeQueueSize = 0;
  state = "unconfigured";
  readonly #init: DecoderInit;

  constructor(init: DecoderInit) {
    this.#init = init;
    FakeDecoder.made.push(this);
  }

  configure(config: unknown): void {
    this.config = config;
    this.state = "configured";
  }

  decode(chunk: FakeChunk): void {
    this.chunks.push(chunk);
  }

  close(): void {
    this.state = "closed";
  }

  /** The browser hands back a decoded frame. */
  output(frame: unknown): void {
    this.#init.output(frame);
  }

  /** The browser reports a decoding error, which closes the decoder. */
  fail(): void {
    this.state = "closed";
    this.#init.error(new Error("decode failed"));
  }
}

/** The last decoder made. */
export const lastDecoder = (): FakeDecoder => {
  const decoder = FakeDecoder.made.at(-1);
  if (!decoder) {
    throw new Error("no decoder was made");
  }
  return decoder;
};
