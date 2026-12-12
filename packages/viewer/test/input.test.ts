import {
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from "vite-plus/test";

import { encodeFrame } from "../src/frames.ts";
import { forwardInput } from "../src/input.ts";
import type { SeatMode } from "../src/types.ts";
import { FakeSocket } from "./fake-socket.ts";
import { connectedSeat, sentFrames } from "./seat.ts";

/**
 * The Seat is 1280×800 CSS pixels; the page lays its canvas out at half
 * that size, 20 pixels from the top and 10 from the left.
 */
const seatOnPage = (
  mode: SeatMode
): ReturnType<typeof connectedSeat> & { inputs: () => unknown[] } => {
  const canvas = document.createElement("canvas");
  document.body.append(canvas);
  vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue(
    new DOMRect(10, 20, 640, 400)
  );
  const seat = connectedSeat(mode, canvas);
  return {
    ...seat,
    inputs: () =>
      sentFrames(seat.socket).flatMap((frame) =>
        frame.type === "input" ? [frame.event] : []
      ),
  };
};

const pointer = (
  canvas: HTMLCanvasElement,
  type: string,
  init: PointerEventInit
): PointerEvent => {
  const event = new PointerEvent(type, {
    cancelable: true,
    pointerId: 1,
    ...init,
  });
  canvas.dispatchEvent(event);
  return event;
};

/** The test DOM's `WheelEvent` lacks `MouseEvent`'s position. */
const wheel = (init: WheelEventInit): WheelEvent => {
  const { clientX = 0, clientY = 0 } = init;
  const event = new WheelEvent("wheel", { cancelable: true, ...init });
  Object.defineProperties(event, {
    clientX: { value: clientX },
    clientY: { value: clientY },
  });
  return event;
};

const key = (
  canvas: HTMLCanvasElement,
  type: "keydown" | "keyup",
  init: KeyboardEventInit
): KeyboardEvent => {
  const event = new KeyboardEvent(type, { cancelable: true, ...init });
  canvas.dispatchEvent(event);
  return event;
};

/** Runs the animation frames the page asked for. */
const nextFrame = (): void => {
  vi.advanceTimersToNextFrame();
};

describe("input from a viewer", () => {
  beforeEach(() => {
    vi.stubGlobal("WebSocket", FakeSocket);
    vi.useFakeTimers({
      toFake: ["requestAnimationFrame", "cancelAnimationFrame"],
    });
  });

  afterEach(() => {
    document.body.replaceChildren();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    FakeSocket.opened.length = 0;
    vi.useRealTimers();
  });

  it("scales pointer positions to the Seat's screen and clamps them to it", () => {
    const { canvas, inputs } = seatOnPage("human");
    pointer(canvas, "pointermove", { clientX: 330, clientY: 220 });
    nextFrame();
    pointer(canvas, "pointermove", { clientX: 9999, clientY: -5 });
    nextFrame();

    expect(inputs()).toStrictEqual([
      { kind: "pointer_move", x: 640, y: 400 },
      { kind: "pointer_move", x: 1279, y: 0 },
    ]);
  });

  it("sends buttons, focuses the canvas and keeps the context menu away", () => {
    const { canvas, inputs } = seatOnPage("human");
    expect(canvas.tabIndex).toBe(0);

    const down = pointer(canvas, "pointerdown", {
      button: 2,
      clientX: 10,
      clientY: 20,
    });
    const menu = new MouseEvent("contextmenu", { cancelable: true });
    canvas.dispatchEvent(menu);
    pointer(canvas, "pointerup", { button: 2, clientX: 10, clientY: 20 });
    pointer(canvas, "pointerdown", { button: 1, clientX: 11, clientY: 21 });
    pointer(canvas, "pointerup", { button: 1, clientX: 11, clientY: 21 });
    const fourth = pointer(canvas, "pointerdown", {
      button: 3,
      clientX: 11,
      clientY: 21,
    });

    expect(document.activeElement).toBe(canvas);
    expect(
      [down, menu, fourth].map((event) => event.defaultPrevented)
    ).toStrictEqual([true, true, false]);
    expect(inputs()).toStrictEqual([
      { button: "right", kind: "pointer_down", x: 0, y: 0 },
      { button: "right", kind: "pointer_up", x: 0, y: 0 },
      { button: "middle", kind: "pointer_down", x: 2, y: 2 },
      { button: "middle", kind: "pointer_up", x: 2, y: 2 },
    ]);
  });

  it("sends a touchpad's scroll in the Seat's pixels, keeping the page still", () => {
    const { canvas, inputs } = seatOnPage("human");
    const pixels = wheel({ clientX: 330, clientY: 220, deltaY: 53.25 });
    canvas.dispatchEvent(pixels);
    nextFrame();
    // The canvas is at half size: the Seat's page moves with the fingers.
    expect(inputs()).toStrictEqual([
      { continuous: true, dx: 0, dy: 106, kind: "wheel", x: 640, y: 400 },
    ]);
    // Fractions of a pixel add up, the half left over included.
    for (const deltaY of [0.125, 0.125]) {
      canvas.dispatchEvent(wheel({ clientX: 330, clientY: 220, deltaY }));
    }
    nextFrame();

    expect(pixels.defaultPrevented).toBeTruthy();
    expect(inputs().slice(1)).toStrictEqual([
      { continuous: true, dx: 0, dy: 1, kind: "wheel", x: 640, y: 400 },
    ]);
  });

  it("sends a wheel's turn in 120ths of a notch, by lines or by pages", () => {
    const { canvas, inputs } = seatOnPage("human");
    canvas.dispatchEvent(
      wheel({ clientX: 330, clientY: 220, deltaX: 0.5, deltaY: 0.25 })
    );
    for (const [deltaMode, deltaY] of [
      [WheelEvent.DOM_DELTA_LINE, 3],
      [WheelEvent.DOM_DELTA_LINE, -1],
      [WheelEvent.DOM_DELTA_PAGE, 1],
    ] as const) {
      canvas.dispatchEvent(
        wheel({ clientX: 330, clientY: 220, deltaMode, deltaY })
      );
      nextFrame();
    }

    // The touchpad's leftover half pixel is no part of the wheel's turn.
    expect(inputs()).toStrictEqual([
      { continuous: true, dx: 1, dy: 0, kind: "wheel", x: 640, y: 400 },
      { continuous: false, dx: 0, dy: 120, kind: "wheel", x: 640, y: 400 },
      { continuous: false, dx: 0, dy: -40, kind: "wheel", x: 640, y: 400 },
      { continuous: false, dx: 0, dy: 120, kind: "wheel", x: 640, y: 400 },
    ]);
  });

  it("lifts a button the browser cancels or the canvas loses, even uncaptured", () => {
    const { canvas, inputs } = seatOnPage("human");
    vi.spyOn(canvas, "setPointerCapture").mockImplementation(() => {
      throw new DOMException("no such pointer", "NotFoundError");
    });
    pointer(canvas, "pointerdown", { button: 0, clientX: 10, clientY: 20 });
    pointer(canvas, "pointercancel", { clientX: 30, clientY: 40 });
    pointer(canvas, "pointerup", { button: 0, clientX: 30, clientY: 40 });
    pointer(canvas, "pointerdown", {
      button: 2,
      clientX: 12,
      clientY: 22,
      pointerId: 2,
    });
    canvas.blur();

    expect(inputs()).toStrictEqual([
      { button: "left", kind: "pointer_down", x: 0, y: 0 },
      { button: "left", kind: "pointer_up", x: 40, y: 40 },
      { button: "right", kind: "pointer_down", x: 4, y: 4 },
      { button: "right", kind: "pointer_up", x: 4, y: 4 },
    ]);
  });

  it("presses and lifts the buttons a held pointer chords as it moves", () => {
    const { canvas, inputs } = seatOnPage("human");
    pointer(canvas, "pointerdown", {
      button: 0,
      buttons: 1,
      clientX: 10,
      clientY: 20,
    });
    pointer(canvas, "pointermove", { buttons: 3, clientX: 11, clientY: 21 });
    pointer(canvas, "pointermove", { buttons: 2, clientX: 12, clientY: 22 });
    pointer(canvas, "pointerup", { button: 2, clientX: 12, clientY: 22 });
    // A pointer pressed elsewhere and dragged in presses nothing.
    pointer(canvas, "pointermove", { buttons: 1, clientX: 13, clientY: 23 });
    nextFrame();

    expect(inputs()).toStrictEqual([
      { button: "left", kind: "pointer_down", x: 0, y: 0 },
      { kind: "pointer_move", x: 2, y: 2 },
      { button: "right", kind: "pointer_down", x: 2, y: 2 },
      { kind: "pointer_move", x: 4, y: 4 },
      { button: "left", kind: "pointer_up", x: 4, y: 4 },
      { button: "right", kind: "pointer_up", x: 4, y: 4 },
      { kind: "pointer_move", x: 6, y: 6 },
    ]);
  });

  it("releases keys and buttons when the window loses focus or hides", () => {
    const { canvas, inputs } = seatOnPage("human");
    key(canvas, "keydown", { code: "AltLeft", key: "Alt" });
    pointer(canvas, "pointerdown", { button: 0, clientX: 10, clientY: 20 });
    window.dispatchEvent(new Event("blur"));
    key(canvas, "keydown", { code: "KeyA", key: "a" });
    vi.spyOn(document, "hidden", "get").mockReturnValue(true);
    document.dispatchEvent(new Event("visibilitychange"));

    expect(document.activeElement).toBe(canvas);
    expect(inputs()).toStrictEqual([
      { code: "AltLeft", keysym: 0xff_e9, kind: "key_down" },
      { button: "left", kind: "pointer_down", x: 0, y: 0 },
      { code: "AltLeft", keysym: 0xff_e9, kind: "key_up" },
      { button: "left", kind: "pointer_up", x: 0, y: 0 },
      { code: "KeyA", keysym: 0x61, kind: "key_down" },
      { code: "KeyA", keysym: 0x61, kind: "key_up" },
    ]);
  });

  it("scrolls nothing for a wheel delta that isn't a number", () => {
    const { canvas, inputs } = seatOnPage("human");
    const scroll = wheel({ clientX: 330, clientY: 220, deltaY: 10 });
    Object.defineProperty(scroll, "deltaX", { value: Number.NaN });
    canvas.dispatchEvent(scroll);
    nextFrame();

    expect(inputs()).toStrictEqual([
      { continuous: true, dx: 0, dy: 20, kind: "wheel", x: 640, y: 400 },
    ]);
  });

  it("forgets keys and buttons held when the person stops driving", () => {
    const { canvas, inputs, socket } = seatOnPage("human");
    const mode = (next: SeatMode): void => {
      socket.receive(encodeFrame({ actorId: "a", mode: next, type: "mode" }));
    };
    key(canvas, "keydown", { code: "KeyA", key: "a" });
    pointer(canvas, "pointerdown", { button: 0, clientX: 10, clientY: 20 });
    mode("agent");
    mode("human");
    key(canvas, "keyup", { code: "KeyA", key: "a" });
    pointer(canvas, "pointerup", { button: 0, clientX: 10, clientY: 20 });

    expect(inputs()).toStrictEqual([
      { code: "KeyA", keysym: 0x61, kind: "key_down" },
      { button: "left", kind: "pointer_down", x: 0, y: 0 },
    ]);
  });

  it("sends keys with their keysym and code, and keeps them from the browser", () => {
    const { canvas, inputs } = seatOnPage("human");
    const tab = key(canvas, "keydown", { code: "Tab", key: "Tab" });
    key(canvas, "keyup", { code: "Tab", key: "Tab" });
    key(canvas, "keydown", { code: "ShiftLeft", key: "Shift" });
    key(canvas, "keydown", { code: "KeyA", key: "A" });
    key(canvas, "keyup", { code: "ShiftLeft", key: "Shift" });
    // Released after Shift, the key reads as "a": the Seat still gets the
    // keysym it went down as.
    key(canvas, "keyup", { code: "KeyA", key: "a" });

    expect(tab.defaultPrevented).toBeTruthy();
    expect(inputs()).toStrictEqual([
      { code: "Tab", keysym: 0xff_09, kind: "key_down" },
      { code: "Tab", keysym: 0xff_09, kind: "key_up" },
      { code: "ShiftLeft", keysym: 0xff_e1, kind: "key_down" },
      { code: "KeyA", keysym: 0x41, kind: "key_down" },
      { code: "ShiftLeft", keysym: 0xff_e1, kind: "key_up" },
      { code: "KeyA", keysym: 0x41, kind: "key_up" },
    ]);
  });

  it("leaves key repeat to the Seat and releases held keys on blur", () => {
    const { canvas, inputs } = seatOnPage("human");
    canvas.focus();
    key(canvas, "keydown", { code: "AltLeft", key: "Alt" });
    const repeat = key(canvas, "keydown", {
      code: "AltLeft",
      key: "Alt",
      repeat: true,
    });
    key(canvas, "keydown", { code: "KeyX", key: "x" });
    key(canvas, "keyup", { code: "KeyX", key: "x" });
    canvas.blur();
    key(canvas, "keyup", { code: "AltLeft", key: "Alt" });

    expect(repeat.defaultPrevented).toBeTruthy();
    expect(inputs()).toStrictEqual([
      { code: "AltLeft", keysym: 0xff_e9, kind: "key_down" },
      { code: "KeyX", keysym: 0x78, kind: "key_down" },
      { code: "KeyX", keysym: 0x78, kind: "key_up" },
      { code: "AltLeft", keysym: 0xff_e9, kind: "key_up" },
    ]);
  });

  it.each(["agent", "observe"] as const)(
    "sends nothing and leaves events to the page in %s mode",
    (mode) => {
      const { canvas, inputs } = seatOnPage(mode);
      const down = pointer(canvas, "pointerdown", {
        button: 0,
        clientX: 50,
        clientY: 50,
      });
      pointer(canvas, "pointermove", { clientX: 60, clientY: 60 });
      const menu = new MouseEvent("contextmenu", { cancelable: true });
      canvas.dispatchEvent(menu);
      const scroll = wheel({ clientX: 50, clientY: 50, deltaY: 10 });
      canvas.dispatchEvent(scroll);
      const tab = key(canvas, "keydown", { code: "Tab", key: "Tab" });

      expect(inputs()).toStrictEqual([]);
      expect(document.activeElement).not.toBe(canvas);
      expect(
        [down, menu, scroll, tab].map((event) => event.defaultPrevented)
      ).toStrictEqual([false, false, false, false]);
    }
  );

  it("sends once the host confirms takeover, and stops on hand back", () => {
    const { canvas, socket, viewer, inputs } = seatOnPage("agent");
    pointer(canvas, "pointermove", { clientX: 10, clientY: 20 });
    socket.receive(new Uint8Array([0x20, 0, 0, 0, 4, 1, 0, 0, 0]));
    expect(viewer.state.mode).toBe("human");
    pointer(canvas, "pointermove", { clientX: 12, clientY: 22 });
    nextFrame();
    socket.receive(new Uint8Array([0x20, 0, 0, 0, 4, 0, 0, 0, 0]));
    pointer(canvas, "pointermove", { clientX: 14, clientY: 24 });

    expect(inputs()).toStrictEqual([{ kind: "pointer_move", x: 4, y: 4 }]);
  });

  it("sends the first move at once, then the latest move and a frame's scrolls added up at its end, in order", () => {
    const { canvas, inputs } = seatOnPage("human");
    for (const clientX of [12, 14, 16]) {
      pointer(canvas, "pointermove", { clientX, clientY: 20 });
    }
    // The gesture's first move waits for no frame.
    expect(inputs()).toStrictEqual([{ kind: "pointer_move", x: 4, y: 0 }]);
    nextFrame();
    // A scroll sends the move queued before it first; a move, the scroll.
    pointer(canvas, "pointermove", { clientX: 18, clientY: 20 });
    canvas.dispatchEvent(wheel({ clientX: 330, clientY: 220, deltaY: 10 }));
    canvas.dispatchEvent(wheel({ clientX: 340, clientY: 230, deltaY: 20 }));
    pointer(canvas, "pointermove", { clientX: 20, clientY: 20 });
    nextFrame();
    // A frame with nothing queued ends the quiet time: the next move goes
    // at once again.
    nextFrame();
    expect(vi.getTimerCount()).toBe(0);
    pointer(canvas, "pointermove", { clientX: 22, clientY: 20 });

    expect(inputs()).toStrictEqual([
      { kind: "pointer_move", x: 4, y: 0 },
      { kind: "pointer_move", x: 12, y: 0 },
      { kind: "pointer_move", x: 16, y: 0 },
      // At the latest scroll's point.
      { continuous: true, dx: 0, dy: 60, kind: "wheel", x: 660, y: 420 },
      { kind: "pointer_move", x: 20, y: 0 },
      { kind: "pointer_move", x: 24, y: 0 },
    ]);
  });

  it("sends a scroll's first turn at once and adds up the rest of its frame", () => {
    const { canvas, inputs } = seatOnPage("human");
    const at = { clientX: 330, clientY: 220 };
    canvas.dispatchEvent(wheel({ ...at, deltaY: 5 }));
    canvas.dispatchEvent(wheel({ ...at, deltaY: 5 }));
    canvas.dispatchEvent(wheel({ ...at, deltaY: 5 }));
    expect(inputs()).toStrictEqual([
      { continuous: true, dx: 0, dy: 10, kind: "wheel", x: 640, y: 400 },
    ]);
    nextFrame();

    expect(inputs().slice(1)).toStrictEqual([
      { continuous: true, dx: 0, dy: 20, kind: "wheel", x: 640, y: 400 },
    ]);
  });

  it("adds up scrolls only of one kind, within the Seat's range, and drops ones that cancel out", () => {
    const { canvas, inputs } = seatOnPage("human");
    const at = { clientX: 330, clientY: 220 };
    // Goes at once, and holds the scrolls that follow to the frame's end.
    pointer(canvas, "pointermove", at);
    canvas.dispatchEvent(wheel({ ...at, deltaX: 5, deltaY: 10 }));
    canvas.dispatchEvent(wheel({ ...at, deltaX: -5, deltaY: -10 }));
    // A wheel after a touchpad sends the touchpad's scroll first.
    canvas.dispatchEvent(wheel({ ...at, deltaY: 4 }));
    const line = WheelEvent.DOM_DELTA_LINE;
    canvas.dispatchEvent(wheel({ ...at, deltaMode: line, deltaY: 1 }));
    canvas.dispatchEvent(wheel({ ...at, deltaMode: line, deltaY: 2 }));
    nextFrame();
    for (const deltaY of [2e9, 2e9]) {
      canvas.dispatchEvent(wheel({ ...at, deltaMode: line, deltaY }));
    }
    nextFrame();
    nextFrame();

    const point = { kind: "wheel", x: 640, y: 400 } as const;
    expect(inputs()).toStrictEqual([
      { kind: "pointer_move", x: 640, y: 400 },
      { continuous: true, dx: 0, dy: 8, ...point },
      { continuous: false, dx: 0, dy: 120, ...point },
      { continuous: false, dx: 0, dy: 0x7f_ff_ff_ff, ...point },
    ]);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("sends queued movement before a button or a key", () => {
    const { canvas, inputs } = seatOnPage("human");
    pointer(canvas, "pointermove", { clientX: 12, clientY: 22 });
    pointer(canvas, "pointerdown", { button: 0, clientX: 12, clientY: 22 });
    pointer(canvas, "pointermove", { buttons: 1, clientX: 14, clientY: 24 });
    pointer(canvas, "pointerup", { button: 0, clientX: 14, clientY: 24 });
    canvas.dispatchEvent(wheel({ clientX: 14, clientY: 24, deltaY: 10 }));
    key(canvas, "keydown", { code: "KeyA", key: "a" });
    pointer(canvas, "pointermove", { clientX: 16, clientY: 26 });
    key(canvas, "keyup", { code: "KeyA", key: "a" });

    expect(inputs()).toStrictEqual([
      { kind: "pointer_move", x: 4, y: 4 },
      { button: "left", kind: "pointer_down", x: 4, y: 4 },
      { kind: "pointer_move", x: 8, y: 8 },
      { button: "left", kind: "pointer_up", x: 8, y: 8 },
      { continuous: true, dx: 0, dy: 20, kind: "wheel", x: 8, y: 8 },
      { code: "KeyA", keysym: 0x61, kind: "key_down" },
      { kind: "pointer_move", x: 12, y: 12 },
      { code: "KeyA", keysym: 0x61, kind: "key_up" },
    ]);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("drops queued movement once the person stops driving or the viewer moves on", () => {
    const { canvas, inputs, socket, viewer } = seatOnPage("human");
    pointer(canvas, "pointermove", { clientX: 12, clientY: 22 });
    pointer(canvas, "pointermove", { clientX: 13, clientY: 23 });
    socket.receive(encodeFrame({ actorId: "a", mode: "agent", type: "mode" }));
    expect(vi.getTimerCount()).toBe(0);
    socket.receive(encodeFrame({ actorId: "a", mode: "human", type: "mode" }));
    pointer(canvas, "pointermove", { clientX: 14, clientY: 24 });
    pointer(canvas, "pointermove", { clientX: 15, clientY: 25 });
    viewer.close();
    nextFrame();

    // Only each gesture's first move, sent before the queue was dropped.
    expect(inputs()).toStrictEqual([
      { kind: "pointer_move", x: 4, y: 4 },
      { kind: "pointer_move", x: 8, y: 8 },
    ]);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("arms no further frame once sending at a frame's end stops the viewer", () => {
    const canvas = document.createElement("canvas");
    document.body.append(canvas);
    vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue(
      new DOMRect(0, 0, 640, 400)
    );
    const stop = new AbortController();
    const sent: unknown[] = [];
    forwardInput(canvas, {
      driving: () => true,
      send: (event) => {
        sent.push(event);
        // The second send, at the frame's end, ends the connection.
        if (sent.length === 2) {
          stop.abort();
        }
      },
      signal: stop.signal,
      viewport: () => ({ dpr: 1, height: 400, width: 640 }),
    });
    pointer(canvas, "pointermove", { clientX: 1, clientY: 1 });
    pointer(canvas, "pointermove", { clientX: 2, clientY: 2 });
    nextFrame();

    expect(sent).toHaveLength(2);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("flushes a queued scroll when the page loses focus or hides", () => {
    const { canvas, inputs } = seatOnPage("human");
    canvas.dispatchEvent(wheel({ clientX: 330, clientY: 220, deltaY: 10 }));
    canvas.dispatchEvent(new Event("blur"));
    expect(vi.getTimerCount()).toBe(0);

    canvas.dispatchEvent(wheel({ clientX: 330, clientY: 220, deltaY: 5 }));
    Object.defineProperty(document, "hidden", {
      configurable: true,
      value: true,
    });
    try {
      document.dispatchEvent(new Event("visibilitychange"));
    } finally {
      Object.defineProperty(document, "hidden", {
        configurable: true,
        value: false,
      });
    }
    expect(vi.getTimerCount()).toBe(0);

    expect(inputs()).toStrictEqual([
      { continuous: true, dx: 0, dy: 20, kind: "wheel", x: 640, y: 400 },
      { continuous: true, dx: 0, dy: 10, kind: "wheel", x: 640, y: 400 },
    ]);
  });

  it("stops listening to a canvas once the viewer moves on", () => {
    const { canvas, viewer } = seatOnPage("human");
    const { socket: next } = connectedSeat(
      "human",
      document.createElement("canvas"),
      viewer
    );
    pointer(canvas, "pointerdown", { button: 0, clientX: 50, clientY: 50 });
    key(canvas, "keydown", { code: "KeyA", key: "a" });

    expect(sentFrames(next)).toStrictEqual([]);
  });
});
