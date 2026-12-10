/**
 * Stand-ins for the browser's media systems, which the test DOM lacks:
 * WebCodecs, Web Audio, `ResizeObserver` and the canvas's 2D context. Each
 * records what the viewer asks of it and lets a test play the browser.
 */
import { vi } from "vite-plus/test";
import type { Mock } from "vite-plus/test";

import { FakeAudioContext } from "./fake-audio-context.ts";
import { FakeAudioWorkletNode } from "./fake-audio-node.ts";
import { FakeChunk } from "./fake-chunk.ts";
import { FakeDecoder } from "./fake-decoder.ts";
import { FakeResizeObserver } from "./fake-resize-observer.ts";

interface Closable {
  closed: boolean;
  close: () => void;
}

/**
 * A decoded picture of the chunk at `timestamp`; tests check that the
 * viewer closes it.
 */
export const decodedFrame = (
  timestamp = 0
): Closable & { timestamp: number } => {
  const frame = {
    close: () => {
      frame.closed = true;
    },
    closed: false,
    timestamp,
  };
  return frame;
};

/** Decoded stereo audio whose planes hold `left` and `right`. */
export const audioData = (
  left: number[],
  right: number[]
): Closable & {
  numberOfFrames: number;
  numberOfChannels: number;
  copyTo: (to: Float32Array, options: { planeIndex: number }) => void;
} =>
  Object.assign(decodedFrame(), {
    copyTo: (to: Float32Array, { planeIndex }: { planeIndex: number }) => {
      to.set(planeIndex === 0 ? left : right);
    },
    numberOfChannels: 2,
    numberOfFrames: left.length,
  });

/** Installs the media stand-ins as the browser's globals. */
export const stubMedia = (): void => {
  vi.stubGlobal("VideoDecoder", FakeDecoder);
  vi.stubGlobal("AudioDecoder", FakeDecoder);
  vi.stubGlobal("EncodedVideoChunk", FakeChunk);
  vi.stubGlobal("EncodedAudioChunk", FakeChunk);
  vi.stubGlobal("AudioContext", FakeAudioContext);
  vi.stubGlobal("AudioWorkletNode", FakeAudioWorkletNode);
  vi.stubGlobal("ResizeObserver", FakeResizeObserver);
};

/** Forgets every stand-in made. */
export const resetMedia = (): void => {
  FakeDecoder.made.length = 0;
  FakeAudioContext.made.length = 0;
  FakeAudioContext.refuseWorklet = false;
  FakeAudioWorkletNode.made.length = 0;
  FakeResizeObserver.made.length = 0;
};

/**
 * Gives every canvas a 2D context that records what is drawn, until
 * `restore` is called.
 */
export const stub2dContext = (): {
  drawImage: Mock<(...args: unknown[]) => void>;
  putImageData: Mock<(...args: unknown[]) => void>;
  restore: () => void;
} => {
  const drawImage = vi.fn<(...args: unknown[]) => void>();
  const putImageData = vi.fn<(...args: unknown[]) => void>();
  const { prototype } = HTMLCanvasElement;
  const original = Object.getOwnPropertyDescriptor(prototype, "getContext");
  Object.defineProperty(prototype, "getContext", {
    configurable: true,
    value: () => ({ drawImage, putImageData }),
  });
  return {
    drawImage,
    putImageData,
    restore: () => {
      if (original) {
        Object.defineProperty(prototype, "getContext", original);
      } else {
        Reflect.deleteProperty(prototype, "getContext");
      }
    },
  };
};
