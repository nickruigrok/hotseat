/**
 * The audio worklet that plays a Seat's sound, written once: the viewer
 * loads {@link workletModule} from a `blob:` URL, and the host serves the
 * same function, built, at `/viewer/audio-worklet.js` for pages whose
 * policy allows no `blob:` scripts.
 */

/** A Seat's audio: 48 kHz stereo. */
export const SAMPLE_RATE = 48_000;

/** The name the worklet registers its processor under. */
export const PROCESSOR = "hotseat-audio";

/** The worklet's message that empties its buffer, as a mute does. */
export const RESET = "reset";

/** The audio worklet scope's base class for processors. */
declare const AudioWorkletProcessor: abstract new () => {
  readonly port: MessagePort;
};

/** Registers a processor class in the audio worklet scope. */
declare const registerProcessor: (
  name: string,
  processor: new () => InstanceType<typeof AudioWorkletProcessor>
) => void;

/**
 * Registers, as `name`, a ring buffer that smooths out packet arrival. It
 * starts playing once it holds 50 ms, stops on running dry until it holds
 * 50 ms again, and drops the oldest samples when it holds more than 100 ms,
 * so latency never grows. Its messages are each channel's samples, or
 * `reset`.
 *
 * Runs in the audio worklet's scope from its own source text, so it uses
 * nothing but its arguments and that scope's globals.
 */
export const registerJitterBuffer = (
  name: string,
  reset: string,
  sampleRate: number
): void => {
  const target = sampleRate * 0.05;
  const max = sampleRate * 0.1;
  // Over 250 ms; a power of two, which wraps cheaply.
  const capacity = 16_384;

  class JitterBuffer extends AudioWorkletProcessor {
    declare channels: [Float32Array, Float32Array];
    declare start: number;
    declare size: number;
    declare playing: boolean;

    constructor() {
      super();
      this.channels = [new Float32Array(capacity), new Float32Array(capacity)];
      this.start = 0;
      this.size = 0;
      this.playing = false;
      this.port.addEventListener("message", ({ data }: MessageEvent) => {
        const message: unknown = data;
        if (message === reset) {
          this.start = 0;
          this.size = 0;
          this.playing = false;
        } else if (Array.isArray(message)) {
          const left: unknown = message[0];
          const right: unknown = message[1];
          if (left instanceof Float32Array && right instanceof Float32Array) {
            this.push(left, right);
          }
        }
      });
      this.port.start();
    }

    push(left: Float32Array, right: Float32Array): void {
      const [leftBuffer, rightBuffer] = this.channels;
      // Only the newest samples that fit are kept, the oldest dropped.
      const length = Math.min(left.length, right.length);
      let from = Math.max(length - capacity, 0);
      const overflow = this.size + (length - from) - capacity;
      if (overflow > 0) {
        this.start = (this.start + overflow) % capacity;
        this.size -= overflow;
      }
      while (from < length) {
        const at = (this.start + this.size) % capacity;
        const run = Math.min(length - from, capacity - at);
        leftBuffer.set(left.subarray(from, from + run), at);
        rightBuffer.set(right.subarray(from, from + run), at);
        from += run;
        this.size += run;
      }
      if (this.size > max) {
        this.start = (this.start + this.size - target) % capacity;
        this.size = target;
      }
    }

    process(_inputs: unknown, [output]: Float32Array[][]): boolean {
      this.playing ||= this.size >= target;
      if (!this.playing || !output) {
        return true;
      }
      const [left, right] = this.channels;
      const frames = output[0]?.length ?? 0;
      let written = 0;
      while (written < frames && this.size > 0) {
        const run = Math.min(
          frames - written,
          this.size,
          capacity - this.start
        );
        for (const [channel, samples] of output.entries()) {
          const source = channel === 0 ? left : right;
          samples.set(source.subarray(this.start, this.start + run), written);
        }
        written += run;
        this.start = (this.start + run) % capacity;
        this.size -= run;
      }
      // Ran dry: it plays again once it holds enough.
      if (written < frames) {
        this.playing = false;
      }
      return true;
    }
  }

  registerProcessor(name, JitterBuffer);
};

/** The worklet's module: {@link registerJitterBuffer}'s own code, called. */
export const workletModule = (): string =>
  `(${registerJitterBuffer.toString()})(${JSON.stringify(PROCESSOR)}, ${JSON.stringify(RESET)}, ${SAMPLE_RATE});`;
