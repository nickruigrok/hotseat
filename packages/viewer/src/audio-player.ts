import type { StreamFrame } from "./types.ts";

/** A Seat's audio: 48 kHz stereo Opus, in 20 ms packets. */
const SAMPLE_RATE = 48_000;
const CHANNELS = 2;

const PROCESSOR = "hotseat-audio";

/** The worklet's message that empties its buffer, as a mute does. */
const RESET = "reset";

/**
 * A ring buffer that smooths out packet arrival. It starts playing once it
 * holds 50 ms, stops on running dry until it holds 50 ms again, and drops
 * the oldest samples when it holds more than 100 ms, so latency never grows.
 * Its messages are each channel's samples, or {@link RESET}.
 */
const JITTER_BUFFER = `
const TARGET = ${SAMPLE_RATE * 0.05};
const MAX = ${SAMPLE_RATE * 0.1};
const CAPACITY = ${SAMPLE_RATE * 0.25};

class JitterBuffer extends AudioWorkletProcessor {
  channels = [new Float32Array(CAPACITY), new Float32Array(CAPACITY)];
  start = 0;
  size = 0;
  playing = false;

  constructor() {
    super();
    this.port.onmessage = ({ data }) => {
      if (data === "${RESET}") {
        this.start = 0;
        this.size = 0;
        this.playing = false;
      } else {
        this.push(data);
      }
    };
  }

  push([left, right]) {
    for (let i = 0; i < left.length; i += 1) {
      if (this.size === CAPACITY) {
        this.start = (this.start + 1) % CAPACITY;
        this.size -= 1;
      }
      const at = (this.start + this.size) % CAPACITY;
      this.channels[0][at] = left[i];
      this.channels[1][at] = right[i];
      this.size += 1;
    }
    if (this.size > MAX) {
      this.start = (this.start + this.size - TARGET) % CAPACITY;
      this.size = TARGET;
    }
  }

  process(_inputs, [output]) {
    this.playing ||= this.size >= TARGET;
    if (!this.playing) {
      return true;
    }
    const frames = output[0].length;
    for (let i = 0; i < frames; i += 1) {
      if (this.size === 0) {
        this.playing = false;
        break;
      }
      for (let channel = 0; channel < output.length; channel += 1) {
        output[channel][i] = this.channels[Math.min(channel, 1)][this.start];
      }
      this.start = (this.start + 1) % CAPACITY;
      this.size -= 1;
    }
    return true;
  }
}

registerProcessor("${PROCESSOR}", JitterBuffer);
`;

const isAvailable = (): boolean =>
  typeof AudioDecoder !== "undefined" &&
  typeof AudioContext !== "undefined" &&
  typeof AudioWorkletNode !== "undefined";

/**
 * Lets a context's state change settle on its own: a refused `resume`,
 * `suspend` or `close` leaves nothing to undo.
 */
const settle = (change: Promise<void>): void => {
  change.catch(() => {
    // Nothing to undo.
  });
};

/** The audio context and its worklet, made on the first unmute. */
interface Graph {
  context: AudioContext;
  moduleUrl: string;
  /** Settles once the worklet's module has loaded. */
  ready: Promise<void>;
}

/**
 * Makes the audio context and starts loading the worklet. The worklet's
 * code ships inside the package, so it needs no file of its own.
 */
const newGraph = (): Graph => {
  const context = new AudioContext({
    latencyHint: "interactive",
    sampleRate: SAMPLE_RATE,
  });
  const moduleUrl = URL.createObjectURL(
    new Blob([JITTER_BUFFER], { type: "text/javascript" })
  );
  // Async, so a page without `audioWorklet` (an insecure origin) rejects
  // rather than throws.
  const ready = (async () => {
    await context.audioWorklet.addModule(moduleUrl);
  })();
  return { context, moduleUrl, ready };
};

const closeGraph = ({ context, moduleUrl }: Graph): void => {
  settle(context.close());
  URL.revokeObjectURL(moduleUrl);
};

/** One channel of decoded audio as 32-bit float samples. */
const channelOf = (
  data: AudioData,
  channel: number
): Float32Array<ArrayBuffer> => {
  const samples = new Float32Array(data.numberOfFrames);
  data.copyTo(samples, {
    format: "f32-planar",
    planeIndex: Math.min(channel, data.numberOfChannels - 1),
  });
  return samples;
};

/**
 * Plays a stream's Opus packets: WebCodecs decodes them and an
 * `AudioWorklet` buffers and plays them. Starts muted, as browsers block
 * sound before a person interacts; unmuting in that interaction starts it.
 * One per connection. Does nothing where the browser lacks WebCodecs audio
 * or `AudioWorklet`.
 */
export class AudioPlayer {
  #muted = true;
  /** Closed, or the browser refused the worklet: no sound for good. */
  #off = false;
  #graph: Graph | null = null;
  /** The worklet, made once and kept across mutes. */
  #node: AudioWorkletNode | null = null;
  #decoder: AudioDecoder | null = null;

  setMuted(muted: boolean): void {
    this.#muted = muted;
    if (muted) {
      // Nothing stale plays on unmute, and the decoder's state goes with it.
      this.#closeDecoder();
      this.#node?.port.postMessage(RESET, []);
      if (this.#graph) {
        settle(this.#graph.context.suspend());
      }
    } else {
      void this.#start();
    }
  }

  decode({ opus, tsUs }: Extract<StreamFrame, { type: "audio" }>): void {
    const decoder = this.#muted ? null : this.#decoderOrNew();
    if (!decoder) {
      return;
    }
    try {
      decoder.decode(
        new EncodedAudioChunk({
          data: opus,
          timestamp: Number(tsUs),
          type: "key",
        })
      );
    } catch {
      this.#closeDecoder();
    }
  }

  close(): void {
    this.#off = true;
    this.#closeDecoder();
    this.#node?.disconnect();
    this.#node = null;
    if (this.#graph) {
      closeGraph(this.#graph);
      this.#graph = null;
    }
  }

  /** Makes the audio context and worklet once, and resumes the context. */
  async #start(): Promise<void> {
    if (this.#off || !isAvailable()) {
      return;
    }
    let graph = this.#graph;
    try {
      graph ??= newGraph();
    } catch {
      this.close();
      return;
    }
    this.#graph = graph;
    // Called before any await, so it still counts as the person's gesture.
    settle(graph.context.resume());
    try {
      await graph.ready;
      if (this.#graph !== graph || this.#node) {
        return;
      }
      const node = new AudioWorkletNode(graph.context, PROCESSOR, {
        numberOfInputs: 0,
        outputChannelCount: [CHANNELS],
      });
      node.connect(graph.context.destination);
      this.#node = node;
    } catch {
      // The page's policy refused the worklet, such as a CSP without
      // `blob:`: no sound on this connection.
      if (this.#graph === graph) {
        this.close();
      }
    }
  }

  #decoderOrNew(): AudioDecoder | null {
    if (this.#decoder || this.#off || !isAvailable()) {
      return this.#decoder;
    }
    const decoder = new AudioDecoder({
      error: () => {
        if (this.#decoder === decoder) {
          this.#decoder = null;
        }
      },
      output: (data) => {
        try {
          if (this.#decoder === decoder) {
            this.#play(data);
          }
        } finally {
          data.close();
        }
      },
    });
    try {
      decoder.configure({
        codec: "opus",
        numberOfChannels: CHANNELS,
        sampleRate: SAMPLE_RATE,
      });
    } catch {
      decoder.close();
      return null;
    }
    this.#decoder = decoder;
    return decoder;
  }

  #play(data: AudioData): void {
    const node = this.#node;
    if (!node) {
      return;
    }
    const channels = [channelOf(data, 0), channelOf(data, 1)];
    node.port.postMessage(
      channels,
      channels.map((channel) => channel.buffer)
    );
  }

  #closeDecoder(): void {
    const decoder = this.#decoder;
    this.#decoder = null;
    if (decoder?.state !== "closed") {
      decoder?.close();
    }
  }
}
