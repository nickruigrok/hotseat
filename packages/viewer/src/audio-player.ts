import {
  PROCESSOR,
  RESET,
  SAMPLE_RATE,
  workletModule,
} from "./audio-worklet.ts";
import type { StreamFrame } from "./types.ts";

/** A Seat's audio is stereo Opus, in 20 ms packets. */
const CHANNELS = 2;

/**
 * How long the context plays on after the last packet before it sleeps: a
 * Seat sends nothing while it is silent, and a sleeping context costs no
 * work. The next packet wakes it.
 */
const QUIET_MS = 1000;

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
  /** The `blob:` URL of the worklet's module, if the graph made one. */
  blobUrl: string | null;
  /** Settles once the worklet's module has loaded. */
  ready: Promise<void>;
}

/**
 * Makes the audio context and starts loading the worklet from `workletUrl`,
 * or else from a `blob:` URL of its code, which ships inside the package.
 */
const newGraph = (workletUrl: string | undefined): Graph => {
  const context = new AudioContext({
    latencyHint: "interactive",
    sampleRate: SAMPLE_RATE,
  });
  const moduleUrl =
    workletUrl ??
    URL.createObjectURL(
      new Blob([workletModule()], { type: "text/javascript" })
    );
  const blobUrl = workletUrl === undefined ? moduleUrl : null;
  // Async, so a page without `audioWorklet` (an insecure origin) rejects
  // rather than throws.
  const ready = (async () => {
    await context.audioWorklet.addModule(moduleUrl);
  })();
  return { blobUrl, context, ready };
};

/** Closes the context, and revokes the `blob:` URL only if it made one. */
const closeGraph = ({ blobUrl, context }: Graph): void => {
  settle(context.close());
  if (blobUrl !== null) {
    URL.revokeObjectURL(blobUrl);
  }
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
  /** Where the worklet's module is served, if not from a `blob:` URL. */
  readonly #workletUrl: string | undefined;
  #muted = true;
  /** Closed, or the browser refused the worklet: no sound for good. */
  #off = false;
  #graph: Graph | null = null;
  /** The worklet, made once and kept across mutes. */
  #node: AudioWorkletNode | null = null;
  #decoder: AudioDecoder | null = null;
  /** Puts the context to sleep once no packet came for a while. */
  #quiet: ReturnType<typeof setTimeout> | undefined;
  /** Whether the context sleeps for the quiet rather than a mute. */
  #asleep = false;

  /**
   * Loads the worklet's module from `workletUrl`, such as the host's
   * `/viewer/audio-worklet.js` for a page whose policy allows no `blob:`
   * scripts, or else from a `blob:` URL of its code.
   */
  constructor(workletUrl?: string) {
    this.#workletUrl = workletUrl;
  }

  setMuted(muted: boolean): void {
    this.#muted = muted;
    clearTimeout(this.#quiet);
    this.#asleep = false;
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
    // Nothing plays muted or before the worklet is up: nothing is decoded.
    if (this.#muted || !this.#node) {
      return;
    }
    this.#heard();
    const decoder = this.#decoderOrNew();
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
    clearTimeout(this.#quiet);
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
      graph ??= newGraph(this.#workletUrl);
    } catch {
      this.close();
      return;
    }
    this.#graph = graph;
    // Called before any await, so it still counts as the person's gesture.
    settle(graph.context.resume());
    this.#heard();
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
      // `blob:` and no worklet URL: no sound on this connection.
      if (this.#graph === graph) {
        this.close();
      }
    }
  }

  /** Wakes a context asleep for the quiet, and starts the quiet over. */
  #heard(): void {
    const graph = this.#graph;
    if (!graph) {
      return;
    }
    if (this.#asleep) {
      this.#asleep = false;
      settle(graph.context.resume());
    }
    clearTimeout(this.#quiet);
    this.#quiet = setTimeout(() => {
      if (this.#graph === graph && !this.#muted) {
        this.#asleep = true;
        settle(graph.context.suspend());
      }
    }, QUIET_MS);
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
