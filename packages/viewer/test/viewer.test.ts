import { setTimeout } from "node:timers/promises";

import {
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from "vite-plus/test";

import { SeatClipboardEvent } from "../src/clipboard-event.ts";
import { decodeFrame, encodeFrame } from "../src/frames.ts";
import { HotseatViewer, INITIAL_VIEWER_STATE } from "../src/viewer.ts";
import { stub2dContext } from "./fake-media.ts";
import { FakeResizeObserver } from "./fake-resize-observer.ts";
import { FakeSocket, lastSocket } from "./fake-socket.ts";
import { config, connectedSeat, sentFrames } from "./seat.ts";

const URL = "wss://hotseat.test/v1/seats/seat_1/stream";

const connected = (): {
  viewer: HotseatViewer;
  canvas: HTMLCanvasElement;
  socket: FakeSocket;
} => {
  const viewer = new HotseatViewer();
  const canvas = document.createElement("canvas");
  viewer.connect({ canvas, token: "tok_abc", url: URL });
  const socket = lastSocket();
  socket.open();
  return { canvas, socket, viewer };
};

describe(HotseatViewer, () => {
  beforeEach(() => {
    vi.stubGlobal("WebSocket", FakeSocket);
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    FakeSocket.opened.length = 0;
  });

  it("connects with the stream protocol and the token as a subprotocol", () => {
    const { viewer, socket } = connected();
    expect(socket.url).toBe(URL);
    expect(socket.protocols).toStrictEqual([
      "hotseat.v1",
      "hotseat.token.tok_abc",
    ]);
    expect(socket.binaryType).toBe("arraybuffer");
    expect(viewer.state.connected).toBeTruthy();
  });

  it("sizes the canvas and takes the mode from the config frame", () => {
    const { viewer, canvas, socket } = connected();
    const changes = vi.fn<(event: Event) => void>();
    viewer.addEventListener("change", changes);

    socket.receive(
      encodeFrame({
        audioCodec: "opus",
        mode: "agent",
        type: "config",
        videoCodec: "avc1.42E01F",
        viewport: { dpr: 2, height: 800, width: 1280 },
      })
    );

    expect([canvas.width, canvas.height]).toStrictEqual([2560, 1600]);
    expect(viewer.state).toMatchObject({
      mode: "agent",
      viewport: { dpr: 2, height: 800, width: 1280 },
    });
    expect(changes).toHaveBeenCalledOnce();
  });

  it("follows the host's mode confirmations", () => {
    const { viewer, socket } = connected();
    socket.receive(
      encodeFrame({ actorId: "user_1", mode: "human", type: "mode" })
    );
    expect(viewer.state.mode).toBe("human");
  });

  it("applies the host's CSS cursor to the canvas, and only a keyword", () => {
    const { canvas, socket } = connected();
    const cursor = (name: string): string => {
      socket.receive(
        encodeFrame({
          hotX: 0,
          hotY: 0,
          image: { kind: "css", name },
          type: "cursor",
        })
      );
      return canvas.style.cursor;
    };

    expect(cursor("text")).toBe("text");
    expect(cursor("nwse-resize")).toBe("nwse-resize");
    expect(cursor("url(https://evil.test/x.png), auto")).toBe("default");
    expect(cursor("pointer; background: red")).toBe("default");
    expect(cursor("TEXT")).toBe("default");
  });

  it("draws an RGBA cursor as an image with its hotspot inside it", () => {
    const canvas2d = stub2dContext();
    vi.spyOn(HTMLCanvasElement.prototype, "toDataURL").mockReturnValue(
      "data:image/png;base64,Y3Vyc29y"
    );
    try {
      const { canvas, socket } = connected();
      const pixels = new Uint8Array([255, 0, 0, 255, 0, 255, 0, 128]);
      socket.receive(
        encodeFrame({
          hotX: 1,
          hotY: 9,
          image: { height: 1, kind: "rgba", pixels, width: 2 },
          type: "cursor",
        })
      );

      expect(canvas.style.cursor).toBe(
        "url(data:image/png;base64,Y3Vyc29y) 1 0, auto"
      );
      const [image] = canvas2d.putImageData.mock.calls[0] ?? [];
      expect(image).toMatchObject({ height: 1, width: 2 });
      expect(image).toHaveProperty("data", new Uint8ClampedArray(pixels));
    } finally {
      canvas2d.restore();
    }
  });

  it("makes each RGBA cursor image a PNG once, whatever its hotspot", () => {
    const canvas2d = stub2dContext();
    const toPng = vi
      .spyOn(HTMLCanvasElement.prototype, "toDataURL")
      .mockReturnValueOnce("data:image/png;base64,QQ==")
      .mockReturnValueOnce("data:image/png;base64,Qg==");
    try {
      const { canvas, socket } = connected();
      const cursor = (pixel: number, hotX: number): string => {
        socket.receive(
          encodeFrame({
            hotX,
            hotY: 0,
            image: {
              height: 1,
              kind: "rgba",
              pixels: new Uint8Array([pixel, 1, 2, 255, 3, 4, 5, 255]),
              width: 2,
            },
            type: "cursor",
          })
        );
        return canvas.style.cursor;
      };

      expect([cursor(10, 0), cursor(20, 0), cursor(10, 1)]).toStrictEqual([
        "url(data:image/png;base64,QQ==) 0 0, auto",
        "url(data:image/png;base64,Qg==) 0 0, auto",
        "url(data:image/png;base64,QQ==) 1 0, auto",
      ]);
      expect(toPng).toHaveBeenCalledTimes(2);
      expect(canvas2d.putImageData).toHaveBeenCalledTimes(2);
    } finally {
      canvas2d.restore();
    }
  });

  it("shows the default cursor for an RGBA image larger than 128 pixels", () => {
    const canvas2d = stub2dContext();
    try {
      const { canvas, socket } = connected();
      socket.receive(
        encodeFrame({
          hotX: 0,
          hotY: 0,
          image: {
            height: 1,
            kind: "rgba",
            pixels: new Uint8Array(129 * 4),
            width: 129,
          },
          type: "cursor",
        })
      );

      expect(canvas.style.cursor).toBe("default");
      expect(canvas2d.putImageData).not.toHaveBeenCalled();
    } finally {
      canvas2d.restore();
    }
  });

  it("bounds the canvas a config frame asks for", () => {
    const { canvas, socket } = connected();
    socket.receive(
      encodeFrame(config("agent", { dpr: 100, height: 2, width: 1280 }))
    );
    expect([canvas.width, canvas.height]).toStrictEqual([16_384, 200]);
  });

  it("drops a tile decoded for the Seat's screen before a new config", async () => {
    const canvas2d = stub2dContext();
    const bitmaps = [
      { close: vi.fn<() => void>() },
      { close: vi.fn<() => void>() },
    ] as const;
    const stale = Promise.withResolvers<(typeof bitmaps)[0]>();
    const fresh = Promise.withResolvers<(typeof bitmaps)[1]>();
    const decoding = [stale, fresh];
    vi.stubGlobal(
      "createImageBitmap",
      async () => await decoding.shift()?.promise
    );
    try {
      const { socket } = connectedSeat("agent");
      const tile = encodeFrame({
        height: 1,
        type: "tile",
        webp: new Uint8Array([1]),
        width: 1,
        x: 3,
        y: 4,
      });
      socket.receive(tile);
      socket.receive(
        encodeFrame(config("agent", { dpr: 1, height: 600, width: 800 }))
      );
      socket.receive(tile);
      stale.resolve(bitmaps[0]);
      fresh.resolve(bitmaps[1]);
      await vi.waitFor(() => {
        expect(bitmaps[1].close).toHaveBeenCalledOnce();
      });

      expect(canvas2d.drawImage.mock.calls).toStrictEqual([[bitmaps[1], 3, 4]]);
      expect(bitmaps[0].close).toHaveBeenCalledOnce();
    } finally {
      canvas2d.restore();
    }
  });

  it("keeps showing the painted picture, stretched, when the screen resizes", async () => {
    const canvas2d = stub2dContext();
    const bitmap = { close: vi.fn<() => void>() };
    vi.stubGlobal(
      "createImageBitmap",
      async () => await Promise.resolve(bitmap)
    );
    try {
      const { canvas, socket } = connected();
      socket.receive(
        encodeFrame(config("agent", { dpr: 1, height: 600, width: 800 }))
      );
      socket.receive(
        encodeFrame({
          height: 1,
          type: "tile",
          webp: new Uint8Array([1]),
          width: 1,
          x: 0,
          y: 0,
        })
      );
      await vi.waitFor(() => {
        expect(bitmap.close).toHaveBeenCalledOnce();
      });
      socket.receive(
        encodeFrame(config("agent", { dpr: 2, height: 600, width: 800 }))
      );

      expect([canvas.width, canvas.height]).toStrictEqual([1600, 1200]);
      const [copied, resized] = canvas2d.drawImage.mock.calls.slice(1);
      expect(copied).toStrictEqual([canvas, 0, 0]);
      expect(resized?.slice(1)).toStrictEqual([0, 0, 1600, 1200]);
      expect(resized?.[0]).toBeInstanceOf(HTMLCanvasElement);
      // A copy, whose pixels are let go once it is painted.
      expect(resized?.[0]).toMatchObject({ height: 0, width: 0 });
    } finally {
      canvas2d.restore();
    }
  });

  it("paints tiles in the order they arrived, though they decode out of order", async () => {
    const canvas2d = stub2dContext();
    const bitmaps = [
      { close: vi.fn<() => void>() },
      { close: vi.fn<() => void>() },
    ] as const;
    const slow = Promise.withResolvers<(typeof bitmaps)[0]>();
    const quick = Promise.withResolvers<(typeof bitmaps)[1]>();
    const decoding = [slow, quick];
    vi.stubGlobal(
      "createImageBitmap",
      async () => await decoding.shift()?.promise
    );
    try {
      const { socket } = connectedSeat("agent");
      socket.receive(
        encodeFrame(config("agent", { dpr: 1, height: 600, width: 800 }))
      );
      for (const x of [1, 2]) {
        socket.receive(
          encodeFrame({
            height: 1,
            type: "tile",
            webp: new Uint8Array([1]),
            width: 1,
            x,
            y: 0,
          })
        );
      }
      quick.resolve(bitmaps[1]);
      await setTimeout(0);
      expect(canvas2d.drawImage).not.toHaveBeenCalled();
      slow.resolve(bitmaps[0]);
      await vi.waitFor(() => {
        expect(bitmaps[1].close).toHaveBeenCalledOnce();
      });

      expect(canvas2d.drawImage.mock.calls).toStrictEqual([
        [bitmaps[0], 1, 0],
        [bitmaps[1], 2, 0],
      ]);
    } finally {
      canvas2d.restore();
    }
  });

  it("draws a tile pixel for pixel on a high-density canvas", async () => {
    const canvas2d = stub2dContext();
    const bitmap = { close: vi.fn<() => void>(), height: 6, width: 10 };
    vi.stubGlobal(
      "createImageBitmap",
      async () => await Promise.resolve(bitmap)
    );
    try {
      const { canvas, socket } = connected();
      socket.receive(
        encodeFrame(config("agent", { dpr: 2, height: 800, width: 1280 }))
      );
      socket.receive(
        encodeFrame({
          height: 6,
          type: "tile",
          webp: new Uint8Array([1]),
          width: 10,
          x: 3,
          y: 4,
        })
      );
      await vi.waitFor(() => {
        expect(bitmap.close).toHaveBeenCalledOnce();
      });

      expect([canvas.width, canvas.height]).toStrictEqual([2560, 1600]);
      expect(canvas2d.drawImage.mock.calls).toStrictEqual([[bitmap, 3, 4]]);
    } finally {
      canvas2d.restore();
    }
  });

  it("hides the cursor for an empty RGBA image and resets it on close", () => {
    const { canvas, socket, viewer } = connected();
    socket.receive(
      encodeFrame({
        hotX: 0,
        hotY: 0,
        image: { height: 0, kind: "rgba", pixels: new Uint8Array(), width: 0 },
        type: "cursor",
      })
    );
    expect(canvas.style.cursor).toBe("none");
    viewer.close();
    expect(canvas.style.cursor).toBe("");
  });

  it("reports the Seat's clipboard, as text when it is text", () => {
    const { viewer, socket } = connected();
    const events: SeatClipboardEvent[] = [];
    viewer.addEventListener("clipboard", (event) => {
      if (event instanceof SeatClipboardEvent) {
        events.push(event);
      }
    });
    const png = new Uint8Array([0x89, 0x50, 0x4e, 0x47]);
    socket.receive(
      encodeFrame({
        data: new TextEncoder().encode("héllo 👋"),
        mime: "text/plain;charset=utf-8",
        type: "clipboard",
      })
    );
    socket.receive(
      encodeFrame({ data: png, mime: "image/png", type: "clipboard" })
    );
    socket.receive(
      encodeFrame({
        data: new Uint8Array([0xff]),
        mime: "text/plain",
        type: "clipboard",
      })
    );

    expect(
      events.map(({ mime, data, text }) => ({ data, mime, text }))
    ).toStrictEqual([
      {
        data: new TextEncoder().encode("héllo 👋"),
        mime: "text/plain;charset=utf-8",
        text: "héllo 👋",
      },
      { data: png, mime: "image/png", text: null },
      { data: new Uint8Array([0xff]), mime: "text/plain", text: null },
    ]);
  });

  it("puts text on the Seat's clipboard", () => {
    const { viewer, socket } = connected();
    viewer.sendClipboard("héllo");
    viewer.sendClipboard("<b>hi</b>", "text/html");

    expect(sentFrames(socket)).toStrictEqual([
      {
        data: new TextEncoder().encode("héllo"),
        mime: "text/plain;charset=utf-8",
        type: "clipboard",
      },
      {
        data: new TextEncoder().encode("<b>hi</b>"),
        mime: "text/html",
        type: "clipboard",
      },
    ]);
  });

  it("asks for takeover and hand back with mode frames", () => {
    const { viewer, socket } = connected();
    viewer.takeOver();
    viewer.handBack({ note: "MFA completed" });

    expect(sentFrames(socket)).toStrictEqual([
      { actorId: "", mode: "human", type: "mode" },
      { actorId: "", mode: "agent", reason: "MFA completed", type: "mode" },
    ]);
    expect(viewer.state.mode).toBe(INITIAL_VIEWER_STATE.mode);
  });

  it("says the person's time zone, and that it watches, as it connects", () => {
    const { socket } = connected();
    const { timeZone } = new Intl.DateTimeFormat().resolvedOptions();
    expect(socket.sent.map((frame) => decodeFrame(frame).frame)).toStrictEqual([
      {
        name: timeZone,
        offsetMinutes: -new Date().getTimezoneOffset() || 0,
        type: "time_zone",
      },
      { active: true, type: "watch" },
    ]);
  });

  it("says it doesn't watch when it connects from a hidden page", () => {
    vi.spyOn(document, "hidden", "get").mockReturnValue(true);
    const { socket } = connected();
    expect(
      socket.sent.map((frame) => decodeFrame(frame).frame).at(-1)
    ).toStrictEqual({ active: false, type: "watch" });
  });

  it("sends nothing before the socket opens", () => {
    const viewer = new HotseatViewer();
    viewer.connect({
      canvas: document.createElement("canvas"),
      token: "t",
      url: URL,
    });
    viewer.takeOver();
    expect(lastSocket().sent).toStrictEqual([]);
  });

  it("skips frames it can't read", () => {
    const { viewer, socket } = connected();
    const before = viewer.state;
    socket.receive(new Uint8Array([0x7f, 0, 0, 0, 0]));
    socket.receive(new Uint8Array([0x20, 0, 0, 0, 1, 9]));
    expect(viewer.state).toBe(before);
  });

  it("closes the socket and reports it disconnected", () => {
    const { viewer, socket } = connected();
    viewer.close();
    expect(socket.readyState).toBe(FakeSocket.CLOSED);
    expect(viewer.state.connected).toBeFalsy();
  });

  it("replaces an earlier connection and resets seat state", () => {
    const { viewer, socket: first } = connected();
    first.receive(
      encodeFrame({
        audioCodec: "opus",
        mode: "human",
        type: "config",
        videoCodec: "avc1.42E01F",
        viewport: { dpr: 2, height: 800, width: 1280 },
      })
    );

    viewer.connect({
      canvas: document.createElement("canvas"),
      token: "next",
      url: URL,
    });
    expect(first.readyState).toBe(FakeSocket.CLOSED);
    expect(lastSocket().protocols).toContain("hotseat.token.next");
    expect(viewer.state).toMatchObject({
      connected: false,
      mode: INITIAL_VIEWER_STATE.mode,
      viewport: null,
    });
  });

  it("says why the host closed the stream, until the page connects again", () => {
    const { socket, viewer } = connectedSeat("human");
    expect(viewer.state.closeReason).toBeNull();
    socket.close(4001, " seat stopped ");
    expect(viewer.state).toMatchObject({
      closeReason: "seat stopped",
      connected: false,
    });

    viewer.connect({
      canvas: document.createElement("canvas"),
      token: "next",
      url: URL,
    });
    expect(viewer.state.closeReason).toBeNull();
    lastSocket().close();
    expect(viewer.state.closeReason).toBe("");
  });

  it("gives the page its canvas back when the host disconnects", () => {
    const { canvas, socket, viewer } = connectedSeat("human");
    canvas.style.cursor = "text";
    socket.close();
    const keydown = new KeyboardEvent("keydown", {
      cancelable: true,
      code: "KeyA",
      key: "a",
    });
    canvas.dispatchEvent(keydown);

    expect(viewer.state.connected).toBeFalsy();
    expect(canvas.style.cursor).toBe("");
    expect(keydown.defaultPrevented).toBeFalsy();
  });

  it("ignores late events from a superseded socket", () => {
    const { viewer, socket: first } = connected();
    viewer.connect({
      canvas: document.createElement("canvas"),
      token: "next",
      url: URL,
    });

    first.open();
    first.receive(encodeFrame({ actorId: "old", mode: "human", type: "mode" }));
    expect(viewer.state).toMatchObject({
      connected: false,
      mode: INITIAL_VIEWER_STATE.mode,
    });
  });
});

const resizes = (socket: FakeSocket): unknown[] =>
  sentFrames(socket).flatMap((frame) =>
    frame.type === "resize" ? [frame.viewport] : []
  );

/** The page lays the last connected canvas out at a new CSS size. */
const layout = (width: number, height: number): void => {
  FakeResizeObserver.made.at(-1)?.resize(width, height);
};

describe("the Seat's screen size", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.stubGlobal("WebSocket", FakeSocket);
    vi.stubGlobal("ResizeObserver", FakeResizeObserver);
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    FakeSocket.opened.length = 0;
    FakeResizeObserver.made.length = 0;
  });

  it("follows the canvas's CSS size once it settles for 150 ms", () => {
    vi.stubGlobal("devicePixelRatio", 1.5);
    const { socket } = connectedSeat("agent");
    layout(900.4, 500);
    vi.advanceTimersByTime(100);
    layout(1000.6, 700.2);
    vi.advanceTimersByTime(149);
    expect(resizes(socket)).toStrictEqual([]);

    vi.advanceTimersByTime(1);
    expect(resizes(socket)).toStrictEqual([
      { dpr: 1.5, height: 700, width: 1000 },
    ]);
  });

  it("resizes once the Seat's screen is known, and not to the size it has", () => {
    vi.stubGlobal("devicePixelRatio", 2);
    const viewer = new HotseatViewer();
    viewer.connect({
      canvas: document.createElement("canvas"),
      token: "t",
      url: URL,
    });
    const socket = lastSocket();
    socket.open();
    layout(1280, 800);
    vi.advanceTimersByTime(150);
    expect(resizes(socket)).toStrictEqual([]);

    socket.receive(encodeFrame(config("agent")));
    expect(resizes(socket)).toStrictEqual([]);

    socket.receive(
      encodeFrame(config("agent", { dpr: 1, height: 600, width: 800 }))
    );
    expect(resizes(socket)).toStrictEqual([
      { dpr: 2, height: 800, width: 1280 },
    ]);
  });

  it("asks once for a size the host clamps, and again once the canvas changes", () => {
    vi.stubGlobal("devicePixelRatio", 2);
    const { socket } = connectedSeat("agent");
    layout(1900, 1000);
    vi.advanceTimersByTime(150);
    const clamped = { dpr: 2, height: 1000, width: 1800 };
    socket.receive(encodeFrame(config("agent", clamped)));
    socket.receive(encodeFrame(config("agent", clamped)));
    layout(1800, 1000);
    vi.advanceTimersByTime(150);
    layout(1900, 1000);
    vi.advanceTimersByTime(150);

    expect(resizes(socket)).toStrictEqual([
      { dpr: 2, height: 1000, width: 1900 },
      { dpr: 2, height: 1000, width: 1900 },
    ]);
  });

  it("leaves an unstyled canvas alone when the first config sizes it", () => {
    vi.stubGlobal("devicePixelRatio", 2);
    const viewer = new HotseatViewer();
    const canvas = document.createElement("canvas");
    viewer.connect({ canvas, token: "t", url: URL });
    const socket = lastSocket();
    socket.open();
    layout(canvas.width, canvas.height);
    vi.advanceTimersByTime(150);
    socket.receive(encodeFrame(config("agent")));
    layout(canvas.width, canvas.height);
    vi.advanceTimersByTime(150);

    expect(resizes(socket)).toStrictEqual([]);
  });

  it("takes a Seat at 1x to the screen's density once", () => {
    vi.stubGlobal("devicePixelRatio", 2);
    const viewer = new HotseatViewer();
    viewer.connect({
      canvas: document.createElement("canvas"),
      token: "t",
      url: URL,
    });
    const socket = lastSocket();
    socket.open();
    const seat = { dpr: 1, height: 800, width: 1280 };
    socket.receive(encodeFrame(config("agent", seat)));
    layout(1280, 800);
    vi.advanceTimersByTime(150);
    socket.receive(encodeFrame(config("agent", { ...seat, dpr: 2 })));
    layout(2560, 1600);
    vi.advanceTimersByTime(150);

    expect(resizes(socket)).toStrictEqual([{ ...seat, dpr: 2 }]);
  });

  it("leaves an unstyled canvas alone, which takes its size from its pixels", () => {
    vi.stubGlobal("devicePixelRatio", 2);
    const { socket } = connectedSeat("agent");
    layout(2560, 1600);
    vi.advanceTimersByTime(150);
    expect(resizes(socket)).toStrictEqual([]);
  });

  it("scales oversized stages proportionally to fit the video encoder limits", () => {
    vi.stubGlobal("devicePixelRatio", 5);
    const { socket } = connectedSeat("agent");
    layout(5120, 2880);
    vi.advanceTimersByTime(150);
    layout(5120, 1440);
    vi.advanceTimersByTime(150);

    // Drawn at 2x, so within 1920 by 1080 CSS pixels.
    expect(resizes(socket)).toStrictEqual([
      { dpr: 4, height: 1080, width: 1920 },
      { dpr: 4, height: 540, width: 1920 },
    ]);
  });

  it.each([
    ["a 13-inch Retina laptop", 2, [1512, 900], [1512, 900]],
    ["a 16-inch Retina laptop", 2, [1728, 1030], [1728, 1030]],
    ["a 5K display", 2, [2560, 1400], [1920, 1050]],
    ["a 5K display turned upright", 2, [1400, 2560], [1050, 1920]],
    ["a 1x display past 1920 wide", 1, [2528, 1241], [2528, 1241]],
    ["a 1x 4K stage", 1, [3840, 2160], [3840, 2160]],
  ] as const)(
    "keeps %s sharp within the video's 3840 by 2160 pixels",
    (_, dpr, [stageWidth, stageHeight], [width, height]) => {
      vi.stubGlobal("devicePixelRatio", dpr);
      const { socket } = connectedSeat("agent");
      layout(stageWidth, stageHeight);
      vi.advanceTimersByTime(150);

      expect(resizes(socket)).toStrictEqual([{ dpr, height, width }]);
    }
  );

  it("keeps read-only viewers from resizing or overwriting the browser clipboard", () => {
    const writeText = vi
      .fn<(text: string) => Promise<void>>()
      .mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { clipboard: { writeText } });
    vi.spyOn(document, "hasFocus").mockReturnValue(true);
    const viewer = new HotseatViewer();
    const canvas = document.createElement("canvas");
    const observeToken = `${btoa(JSON.stringify({ mode: "observe" })).replaceAll("=", "")}.sig`;
    viewer.connect({ canvas, token: observeToken, url: URL });
    const socket = lastSocket();
    socket.open();
    socket.receive(encodeFrame(config("human")));
    layout(1000, 700);
    vi.advanceTimersByTime(150);
    socket.receive(
      encodeFrame({
        data: new TextEncoder().encode("secret"),
        mime: "text/plain;charset=utf-8",
        type: "clipboard",
      })
    );

    expect(resizes(socket)).toStrictEqual([]);
    expect(writeText).not.toHaveBeenCalled();
  });

  it("follows the size of the element the page names, whatever the canvas's", () => {
    vi.stubGlobal("devicePixelRatio", 1);
    const viewer = new HotseatViewer();
    const canvas = document.createElement("canvas");
    const stage = document.createElement("main");
    viewer.connect({ canvas, resizeTarget: stage, token: "t", url: URL });
    const socket = lastSocket();
    socket.open();
    socket.receive(encodeFrame(config("agent")));
    expect(FakeResizeObserver.made.at(-1)?.observed).toBe(stage);
    // A stage the size of the canvas's pixels is still followed.
    layout(canvas.width, canvas.height);
    vi.advanceTimersByTime(150);

    expect(resizes(socket)).toStrictEqual([
      { dpr: 1, height: canvas.height, width: canvas.width },
    ]);
  });

  it("stops watching on close, dropping a resize still waiting", () => {
    const { socket, viewer } = connectedSeat("agent");
    const observer = FakeResizeObserver.made.at(-1);
    layout(640, 480);
    viewer.close();

    expect(vi.getTimerCount()).toBe(0);
    expect(observer?.observed).toBeNull();
    expect(resizes(socket)).toStrictEqual([]);
  });
});
