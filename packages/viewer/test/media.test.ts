import { setTimeout } from "node:timers/promises";

import {
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from "vite-plus/test";

import { encodeFrame } from "../src/frames.ts";
import { HotseatViewer } from "../src/viewer.ts";
import { FakeAudioContext } from "./fake-audio-context.ts";
import { FakeAudioWorkletNode } from "./fake-audio-node.ts";
import { FakeDecoder, lastDecoder } from "./fake-decoder.ts";
import {
  audioData,
  decodedFrame,
  resetMedia,
  stub2dContext,
  stubMedia,
} from "./fake-media.ts";
import { FakeSocket } from "./fake-socket.ts";
import {
  STREAM_URL,
  allSentFrames,
  config,
  connectedSeat,
  sentFrames,
} from "./seat.ts";

const video = (keyframe: boolean, tsUs: bigint): Uint8Array =>
  encodeFrame({
    h264: new Uint8Array([0, 0, 0, 1, 0x65]),
    keyframe,
    tsUs,
    type: "video",
  });

const audio = (tsUs: bigint): Uint8Array =>
  encodeFrame({
    opus: new Uint8Array([0xfc, 0xff, 0xfe]),
    tsUs,
    type: "audio",
  });

const tile = (x: number, y: number): Uint8Array =>
  encodeFrame({
    height: 1,
    type: "tile",
    webp: new Uint8Array([1]),
    width: 2,
    x,
    y,
  });

/** How many keyframes the viewer asked the Seat for. */
const keyframeRequests = (socket: FakeSocket): number =>
  sentFrames(socket).filter(({ type }) => type === "request_keyframe").length;

const chunkTypes = (decoder: FakeDecoder): string[] =>
  decoder.chunks.map(({ type }) => type);

/** Each decoder made, with its state and the chunks it took. */
const decodersMade = (): [string, string[]][] =>
  FakeDecoder.made.map((made) => [made.state, chunkTypes(made)]);

/** The worklet processor, as the audio thread drives it. */
interface Processor {
  port: EventTarget;
  process: (inputs: unknown[], outputs: Float32Array[][]) => boolean;
}

/** Runs the module the viewer hands the audio worklet, and makes its processor. */
const workletProcessor = async (): Promise<Processor> => {
  const createUrl = vi.spyOn(URL, "createObjectURL");
  await unmuted();
  const [module] = createUrl.mock.calls.at(-1) ?? [];
  if (!(module instanceof Blob)) {
    throw new TypeError("the viewer loaded no worklet module");
  }
  const made: Processor[] = [];
  vi.stubGlobal(
    "AudioWorkletProcessor",
    class {
      port = Object.assign(new EventTarget(), {
        start: (): undefined => undefined,
      });
    }
  );
  vi.stubGlobal(
    "registerProcessor",
    (_name: string, JitterBuffer: new () => Processor) => {
      made.push(new JitterBuffer());
    }
  );
  const source = Buffer.from(await module.text()).toString("base64");
  // The module is the worklet's own code, run as the audio thread would.
  const url = `data:text/javascript;base64,${source}`;
  await import(url);
  const [processor] = made;
  if (!processor) {
    throw new TypeError("the worklet registered no processor");
  }
  return processor;
};

/** Unmutes and waits for the worklet to load and play into the speakers. */
const unmuted = async (): Promise<ReturnType<typeof connectedSeat>> => {
  const seat = connectedSeat("agent");
  seat.viewer.setMuted(false);
  await vi.waitFor(() => {
    expect(FakeAudioWorkletNode.made).toHaveLength(1);
  });
  return seat;
};

describe("a Seat's media", () => {
  let canvas2d: ReturnType<typeof stub2dContext>;

  beforeEach(() => {
    vi.stubGlobal("WebSocket", FakeSocket);
    stubMedia();
    canvas2d = stub2dContext();
  });

  afterEach(() => {
    canvas2d.restore();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    resetMedia();
    FakeSocket.opened.length = 0;
  });

  describe("H.264 video", () => {
    it("waits for a keyframe, then decodes with the Seat's codec", () => {
      const { socket } = connectedSeat("agent");
      socket.receive(video(false, 1n));
      expect(FakeDecoder.made).toStrictEqual([]);

      socket.receive(video(true, 2n));
      socket.receive(video(false, 3n));

      const decoder = lastDecoder();
      expect(decoder.config).toStrictEqual({
        codec: "avc1.42E01F",
        hardwareAcceleration: "no-preference",
        optimizeForLatency: true,
      });
      expect(
        decoder.chunks.map(({ type, timestamp }) => [type, timestamp])
      ).toStrictEqual([
        ["key", 2],
        ["delta", 3],
      ]);
    });

    it("asks the Seat for a keyframe at most once a second while it has none", () => {
      vi.useFakeTimers({ toFake: ["performance"] });
      try {
        const { socket } = connectedSeat("agent");
        socket.receive(video(false, 1n));
        socket.receive(video(false, 2n));
        expect(keyframeRequests(socket)).toBe(1);
        vi.advanceTimersByTime(1000);
        socket.receive(video(false, 3n));
        expect(keyframeRequests(socket)).toBe(2);

        socket.receive(video(true, 4n));
        vi.advanceTimersByTime(1000);
        socket.receive(video(false, 5n));
        expect(keyframeRequests(socket)).toBe(2);
      } finally {
        vi.useRealTimers();
      }
    });

    it.each([
      ["h264", "avc1.42001f"],
      ["avc3.640028", "avc3.640028"],
    ])("takes the codec %s as %s", (codec, used) => {
      const { socket } = connectedSeat("agent");
      socket.receive(encodeFrame(config("agent", undefined, codec)));
      socket.receive(video(true, 1n));
      expect(lastDecoder().config).toMatchObject({ codec: used });
    });

    it("starts a new decoder at a keyframe once the browser closed the last", () => {
      const { socket } = connectedSeat("agent");
      socket.receive(video(true, 1n));
      const reclaimed = lastDecoder();
      reclaimed.state = "closed";
      socket.receive(video(false, 2n));
      socket.receive(video(true, 3n));

      expect(chunkTypes(reclaimed)).toStrictEqual(["key"]);
      expect(chunkTypes(lastDecoder())).toStrictEqual(["key"]);
      expect(FakeDecoder.made).toHaveLength(2);
    });

    it("draws each picture over the canvas and closes it", () => {
      const { canvas, socket } = connectedSeat("agent");
      socket.receive(video(true, 1n));
      const picture = decodedFrame(1);
      lastDecoder().output(picture);

      expect(canvas2d.drawImage).toHaveBeenCalledExactlyOnceWith(
        picture,
        0,
        0,
        2560,
        1600
      );
      expect(canvas.width).toBe(2560);
      expect(picture.closed).toBeTruthy();
    });

    it("asks for a keyframe after a decoder error and decodes it in software", () => {
      const { socket } = connectedSeat("agent");
      socket.receive(video(true, 1n));
      const broken = lastDecoder();
      broken.fail();
      expect(keyframeRequests(socket)).toBe(1);
      socket.receive(video(false, 2n));
      socket.receive(video(true, 3n));

      const next = lastDecoder();
      expect(next).not.toBe(broken);
      expect(chunkTypes(broken)).toStrictEqual(["key"]);
      expect(chunkTypes(next)).toStrictEqual(["key"]);
      expect(next.config).toMatchObject({
        hardwareAcceleration: "prefer-software",
      });
    });

    it("keeps every frame while a decoder stays under its backlog cap", () => {
      const { socket } = connectedSeat("agent");
      socket.receive(video(true, 1n));
      lastDecoder().decodeQueueSize = 11;
      socket.receive(video(false, 2n));
      socket.receive(video(false, 3n));

      expect(decodersMade()).toStrictEqual([
        ["configured", ["key", "delta", "delta"]],
      ]);
      expect(keyframeRequests(socket)).toBe(0);
    });

    it("paints a picture at once, past the frames the decoder gave nothing for", () => {
      const { socket } = connectedSeat("agent");
      for (const tsUs of [1n, 2n, 3n]) {
        socket.receive(video(tsUs === 1n, tsUs));
      }
      const skipped = decodedFrame(2);
      const newest = decodedFrame(3);
      // A picture for a frame it isn't waiting on is closed unpainted.
      lastDecoder().output(decodedFrame(9));
      lastDecoder().output(newest);
      lastDecoder().output(skipped);

      expect(canvas2d.drawImage.mock.calls).toStrictEqual([
        [newest, 0, 0, 2560, 1600],
      ]);
      expect([skipped.closed, newest.closed]).toStrictEqual([true, true]);
    });

    it("starts over at the next keyframe on a new config", () => {
      const { socket } = connectedSeat("agent");
      socket.receive(video(true, 1n));
      const first = lastDecoder();
      socket.receive(
        encodeFrame(config("agent", { dpr: 1, height: 600, width: 800 }))
      );
      socket.receive(video(false, 2n));

      expect(first.state).toBe("closed");
      expect(FakeDecoder.made).toStrictEqual([first]);
    });

    it("paints a tile after the picture of the video frame before it", async () => {
      const bitmap = { close: vi.fn<() => void>(), height: 1, width: 2 };
      vi.stubGlobal(
        "createImageBitmap",
        async () => await Promise.resolve(bitmap)
      );
      const { socket } = connectedSeat("agent");
      socket.receive(video(true, 1n));
      socket.receive(tile(3, 4));
      // The tile decodes first, and waits for the picture under it.
      await setTimeout(0);
      expect(canvas2d.drawImage).not.toHaveBeenCalled();
      const picture = decodedFrame(1);
      lastDecoder().output(picture);

      expect(canvas2d.drawImage.mock.calls).toStrictEqual([
        [picture, 0, 0, 2560, 1600],
        [bitmap, 3, 4],
      ]);
      expect(bitmap.close).toHaveBeenCalledOnce();
    });

    it("paints a newer picture of the whole screen at once, and no tile still decoding under it", async () => {
      const decoding = Promise.withResolvers<{ close: () => void }>();
      vi.stubGlobal("createImageBitmap", async () => await decoding.promise);
      const { socket } = connectedSeat("agent");
      socket.receive(tile(0, 0));
      socket.receive(video(true, 1n));
      const picture = decodedFrame(1);
      lastDecoder().output(picture);
      expect(canvas2d.drawImage.mock.calls).toStrictEqual([
        [picture, 0, 0, 2560, 1600],
      ]);
      const bitmap = { close: vi.fn<() => void>() };
      decoding.resolve(bitmap);
      await vi.waitFor(() => {
        expect(bitmap.close).toHaveBeenCalledOnce();
      });

      expect(canvas2d.drawImage.mock.calls).toStrictEqual([
        [picture, 0, 0, 2560, 1600],
      ]);
    });

    it("paints the tiles after a video frame the decoder gave nothing for", async () => {
      vi.useFakeTimers({ toFake: ["setTimeout"] });
      try {
        const bitmap = { close: vi.fn<() => void>(), height: 1, width: 2 };
        vi.stubGlobal(
          "createImageBitmap",
          async () => await Promise.resolve(bitmap)
        );
        const { socket } = connectedSeat("agent");
        socket.receive(video(true, 1n));
        socket.receive(video(false, 2n));
        const picture = decodedFrame(1);
        lastDecoder().output(picture);
        // The decoder drops frame 2 without a word; a tile follows.
        socket.receive(tile(3, 4));
        await vi.advanceTimersByTimeAsync(199);
        expect(canvas2d.drawImage).toHaveBeenCalledOnce();
        await vi.advanceTimersByTimeAsync(1);

        expect(canvas2d.drawImage.mock.calls).toStrictEqual([
          [picture, 0, 0, 2560, 1600],
          [bitmap, 3, 4],
        ]);
        expect(bitmap.close).toHaveBeenCalledOnce();
        // Its picture, late after all, is closed unpainted.
        const late = decodedFrame(2);
        lastDecoder().output(late);
        expect(late.closed).toBeTruthy();
        expect(canvas2d.drawImage).toHaveBeenCalledTimes(2);
      } finally {
        vi.useRealTimers();
      }
    });

    it("cancels pending settle timers on normal decode and viewer close", () => {
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
      try {
        const bitmap = { close: vi.fn<() => void>(), height: 1, width: 2 };
        vi.stubGlobal(
          "createImageBitmap",
          async () => await Promise.resolve(bitmap)
        );
        const { socket, viewer } = connectedSeat("agent");
        socket.receive(video(true, 1n));
        socket.receive(tile(0, 0));
        expect(vi.getTimerCount()).toBe(1);
        // Normal decode cancels its settle timer immediately.
        lastDecoder().output(decodedFrame(1));
        expect(vi.getTimerCount()).toBe(0);
        // Closing the viewer cancels any pending settle timer too.
        socket.receive(video(false, 2n));
        socket.receive(tile(1, 1));
        expect(vi.getTimerCount()).toBe(1);
        viewer.close();
        expect(vi.getTimerCount()).toBe(0);
      } finally {
        vi.useRealTimers();
      }
    });

    it("resets a decoder whose queue falls behind and resumes at a keyframe", () => {
      const { socket } = connectedSeat("agent");
      socket.receive(video(true, 1n));
      const slow = lastDecoder();
      slow.decodeQueueSize = 12;
      socket.receive(video(false, 2n));
      expect(slow.state).toBe("closed");
      expect(keyframeRequests(socket)).toBe(1);
      socket.receive(video(false, 3n));
      socket.receive(video(true, 4n));
      expect(FakeDecoder.made).toHaveLength(2);
      expect(chunkTypes(lastDecoder())).toStrictEqual(["key"]);
    });

    it("resets and decodes immediately when a keyframe arrives on a backed-up decoder", () => {
      const { socket } = connectedSeat("agent");
      socket.receive(video(true, 1n));
      const slow = lastDecoder();
      slow.decodeQueueSize = 12;
      socket.receive(video(true, 2n));
      expect(slow.state).toBe("closed");
      expect(FakeDecoder.made).toHaveLength(2);
      expect(chunkTypes(lastDecoder())).toStrictEqual(["key"]);
    });

    it("draws nothing once the viewer closes, and still closes the picture", () => {
      const { socket, viewer } = connectedSeat("agent");
      socket.receive(video(true, 1n));
      const decoder = lastDecoder();
      viewer.close();
      const late = decodedFrame();
      decoder.output(late);

      expect(decoder.state).toBe("closed");
      expect(canvas2d.drawImage).not.toHaveBeenCalled();
      expect(late.closed).toBeTruthy();
    });

    it("skips video where the browser can't decode it", () => {
      vi.stubGlobal("VideoDecoder", undefined);
      const { socket, viewer } = connectedSeat("agent");
      socket.receive(video(true, 1n));
      expect(viewer.state.connected).toBeTruthy();
    });

    it("lets go of the decoder while the page is hidden and watches again once it shows", () => {
      const decodeImage = vi.fn<typeof createImageBitmap>();
      vi.stubGlobal("createImageBitmap", decodeImage);
      const { canvas, socket } = connectedSeat("agent");
      socket.receive(video(true, 1n));
      const shown = lastDecoder();
      const page = canvas.ownerDocument;
      const hidden = vi.spyOn(page, "hidden", "get").mockReturnValue(true);
      page.dispatchEvent(new Event("visibilitychange"));
      socket.receive(video(true, 2n));
      socket.receive(tile(0, 0));

      // The decoder went, and nothing was decoded or asked for meanwhile.
      expect([
        shown.state,
        FakeDecoder.made.length,
        decodeImage.mock.calls.length,
        keyframeRequests(socket),
      ]).toStrictEqual(["closed", 1, 0, 0]);

      hidden.mockReturnValue(false);
      page.dispatchEvent(new Event("visibilitychange"));
      // Watching again brings the whole screen: no keyframe is asked for.
      expect(
        allSentFrames(socket).flatMap((frame) =>
          frame.type === "watch" ? [frame.active] : []
        )
      ).toStrictEqual([true, false, true]);
      expect(keyframeRequests(socket)).toBe(0);
      socket.receive(video(true, 3n));
      expect(chunkTypes(lastDecoder())).toStrictEqual(["key"]);
    });
  });

  describe("Opus audio", () => {
    it("stays silent and decodes nothing while muted", () => {
      const { socket, viewer } = connectedSeat("agent");
      socket.receive(audio(1n));
      expect(viewer.state.muted).toBeTruthy();
      expect(FakeDecoder.made).toStrictEqual([]);
      expect(FakeAudioContext.made).toStrictEqual([]);
    });

    it("unmuting starts a 48 kHz stereo worklet playing to the speakers", async () => {
      await unmuted();
      const [context] = FakeAudioContext.made;
      const [node] = FakeAudioWorkletNode.made;
      expect(context?.options).toStrictEqual({
        latencyHint: "interactive",
        sampleRate: 48_000,
      });
      expect(context?.state).toBe("running");
      expect(node?.output).toBe(context?.destination);
      expect(node?.options).toMatchObject({ outputChannelCount: [2] });
    });

    it("decodes Opus and hands both channels to the worklet", async () => {
      const { socket } = await unmuted();
      const [node] = FakeAudioWorkletNode.made;
      socket.receive(audio(20_000n));
      const decoder = lastDecoder();
      expect(decoder.config).toStrictEqual({
        codec: "opus",
        numberOfChannels: 2,
        sampleRate: 48_000,
      });
      expect(
        decoder.chunks.map(({ type, timestamp }) => [type, timestamp])
      ).toStrictEqual([["key", 20_000]]);

      const sound = audioData([0.5, -0.5], [0.25, -0.25]);
      decoder.output(sound);
      expect(node?.messages).toStrictEqual([
        [new Float32Array([0.5, -0.5]), new Float32Array([0.25, -0.25])],
      ]);
      expect(sound.closed).toBeTruthy();
    });

    it("lets the context sleep while no sound comes, and wakes it for the next", async () => {
      const { socket } = await unmuted();
      const [context] = FakeAudioContext.made;
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
      try {
        socket.receive(audio(1n));
        vi.advanceTimersByTime(999);
        expect(context?.state).toBe("running");
        socket.receive(audio(2n));
        vi.advanceTimersByTime(999);
        expect(context?.state).toBe("running");
        vi.advanceTimersByTime(1);
        expect(context?.state).toBe("suspended");

        socket.receive(audio(3n));
        expect(context?.state).toBe("running");
        expect(lastDecoder().chunks).toHaveLength(3);
      } finally {
        vi.useRealTimers();
      }
    });

    it("mutes by suspending, emptying the worklet and closing the decoder", async () => {
      const { socket, viewer } = await unmuted();
      const [context] = FakeAudioContext.made;
      const [node] = FakeAudioWorkletNode.made;
      socket.receive(audio(1n));
      const decoder = lastDecoder();

      viewer.setMuted(true);
      socket.receive(audio(2n));
      const muted = audioData([1], [1]);
      decoder.output(muted);

      expect(context?.state).toBe("suspended");
      expect(node?.messages).toStrictEqual(["reset"]);
      expect(decoder.state).toBe("closed");
      expect(decoder.chunks).toHaveLength(1);
      expect(muted.closed).toBeTruthy();
    });

    it("unmutes again into the same context, worklet and a new decoder", async () => {
      const { socket, viewer } = await unmuted();
      const [context] = FakeAudioContext.made;
      socket.receive(audio(1n));
      const first = lastDecoder();
      for (let round = 0; round < 3; round += 1) {
        viewer.setMuted(true);
        viewer.setMuted(false);
      }
      await Promise.resolve();
      socket.receive(audio(2n));

      expect(FakeAudioContext.made).toStrictEqual([context]);
      expect(FakeAudioWorkletNode.made).toHaveLength(1);
      expect(context?.state).toBe("running");
      expect(lastDecoder()).not.toBe(first);
      expect(lastDecoder().chunks).toHaveLength(1);
    });

    it("turns sound off for the connection when the page refuses the worklet", async () => {
      const revoke = vi.spyOn(URL, "revokeObjectURL");
      vi.spyOn(FakeAudioContext.prototype, "resume").mockRejectedValue(
        new Error("autoplay blocked")
      );
      FakeAudioContext.refuseWorklet = true;
      const { socket, viewer } = connectedSeat("agent");
      viewer.setMuted(false);
      const [context] = FakeAudioContext.made;
      await vi.waitFor(() => {
        expect(context?.state).toBe("closed");
      });
      socket.receive(audio(1n));
      viewer.setMuted(true);
      viewer.setMuted(false);

      expect(revoke).toHaveBeenCalledWith(context?.modules[0]);
      expect(FakeAudioContext.made).toStrictEqual([context]);
      expect(FakeAudioWorkletNode.made).toStrictEqual([]);
      expect(FakeDecoder.made).toStrictEqual([]);
    });

    it("releases the decoder, worklet and context on close", async () => {
      const revoke = vi.spyOn(URL, "revokeObjectURL");
      const { socket, viewer } = await unmuted();
      socket.receive(audio(1n));
      const [context] = FakeAudioContext.made;
      const decoder = lastDecoder();
      viewer.close();

      expect(decoder.state).toBe("closed");
      expect(context?.state).toBe("closed");
      expect(FakeAudioWorkletNode.made.at(-1)?.output).toBeNull();
      expect(revoke).toHaveBeenCalledWith(context?.modules[0]);
    });

    it("releases video and sound when the host disconnects", async () => {
      const { socket } = await unmuted();
      socket.receive(video(true, 1n));
      socket.receive(audio(2n));
      const decoders = [...FakeDecoder.made];
      socket.close();

      expect(decoders.map(({ state }) => state)).toStrictEqual([
        "closed",
        "closed",
      ]);
      expect(FakeAudioContext.made[0]?.state).toBe("closed");
    });

    it("keeps the person's unmute across reconnects", async () => {
      const { viewer } = await unmuted();
      const [first] = FakeAudioContext.made;
      connectedSeat("agent", document.createElement("canvas"), viewer);

      await vi.waitFor(() => {
        expect(FakeAudioWorkletNode.made).toHaveLength(2);
      });
      expect(first?.state).toBe("closed");
      expect(FakeAudioContext.made.at(-1)?.state).toBe("running");
    });

    it("loads the worklet from the URL the page serves it at, and never revokes it", async () => {
      const createUrl = vi.spyOn(URL, "createObjectURL");
      const revoke = vi.spyOn(URL, "revokeObjectURL");
      const viewer = new HotseatViewer();
      viewer.connect({
        audioWorkletUrl: "/viewer/audio-worklet.js",
        canvas: document.createElement("canvas"),
        token: "tok_abc",
        url: STREAM_URL,
      });
      viewer.setMuted(false);
      await vi.waitFor(() => {
        expect(FakeAudioWorkletNode.made).toHaveLength(1);
      });
      viewer.close();

      expect(FakeAudioContext.made[0]?.modules).toStrictEqual([
        "/viewer/audio-worklet.js",
      ]);
      expect(FakeAudioContext.made[0]?.state).toBe("closed");
      expect(createUrl).not.toHaveBeenCalled();
      expect(revoke).not.toHaveBeenCalled();
    });

    it("makes no node for a viewer that closed while the worklet loaded", async () => {
      const { viewer } = connectedSeat("agent");
      viewer.setMuted(false);
      viewer.close();
      await Promise.resolve();
      await Promise.resolve();

      expect(FakeAudioContext.made[0]?.state).toBe("closed");
      expect(FakeAudioWorkletNode.made).toStrictEqual([]);
    });

    it("skips audio where the browser can't play it", () => {
      vi.stubGlobal("AudioWorkletNode", undefined);
      const { socket, viewer } = connectedSeat("agent");
      viewer.setMuted(false);
      socket.receive(audio(1n));

      expect(viewer.state.muted).toBeFalsy();
      expect(FakeAudioContext.made).toStrictEqual([]);
      expect(FakeDecoder.made).toStrictEqual([]);
    });

    it("buffers 50 ms in the worklet, plays in order, trims to 50 ms and refills", async () => {
      const processor = await workletProcessor();
      let sent = 0;
      const push = (count: number): void => {
        const left = Float32Array.from({ length: count }, (_, i) => sent + i);
        sent += count;
        processor.port.dispatchEvent(
          new MessageEvent("message", { data: [left, left.map((v) => v * 2)] })
        );
      };
      /** One render quantum's first frame, left and right; null for silence. */
      const play = (): number[] | null => {
        const [left, right] = [new Float32Array(128), new Float32Array(128)];
        processor.process([], [[left, right]]);
        return left.some((v) => v !== 0) ? [left[0] ?? 0, right[0] ?? 0] : null;
      };

      push(2399);
      const waiting = play();
      push(1);
      // 100 quanta through a 12,000-sample ring: it wraps around, in order.
      const played = Array.from({ length: 100 }, () => {
        push(128);
        return play()?.[0];
      });
      push(6000);
      const newest = sent;
      const trimmed = play()?.[0];
      const drained = Array.from({ length: 18 }, play).at(-1)?.[0];
      push(2399);
      const underrun = play();
      processor.port.dispatchEvent(
        new MessageEvent("message", { data: "reset" })
      );
      push(2400);
      const reset = play();

      expect([waiting, underrun]).toStrictEqual([null, null]);
      expect(played).toStrictEqual(
        Array.from({ length: 100 }, (_, i) => i * 128)
      );
      expect([trimmed, drained]).toStrictEqual([
        newest - 2400,
        newest - 2400 + 18 * 128,
      ]);
      expect(reset).toStrictEqual([sent - 2400, (sent - 2400) * 2]);
    });
  });
});
