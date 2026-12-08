import { keysymOf } from "./keysym.ts";
import type { InputEvent, MouseButton, Viewport } from "./types.ts";

/** DOM `MouseEvent.button` values, by index. */
const BUTTONS: readonly MouseButton[] = ["left", "middle", "right"];

/** Pixels per wheel line, for browsers that scroll by lines. */
const LINE_HEIGHT = 16;
const I32_MAX = 0x7f_ff_ff_ff;

const clamp = (value: number, min: number, max: number): number =>
  Math.min(Math.max(value, min), max);

export interface InputOptions {
  /** Whether input goes to the Seat: only while a person drives it. */
  driving: () => boolean;
  /** The Seat's screen, which pointer positions are scaled to. */
  viewport: () => Viewport | null;
  send: (event: InputEvent) => void;
  /** Removes every listener when aborted. */
  signal: AbortSignal;
}

/** A button the Seat holds down, and where it went down. */
interface Press {
  button: MouseButton;
  x: number;
  y: number;
}

/**
 * Forwards the canvas's pointer, wheel and keyboard events to the Seat while
 * a person drives it, and leaves them to the page otherwise. Returns what
 * forgets the keys and buttons held, for when the person stops driving: the
 * Seat releases them itself then.
 */
export const forwardInput = (
  canvas: HTMLCanvasElement,
  { driving, viewport, send, signal }: InputOptions
): (() => void) => {
  if (!canvas.hasAttribute("tabindex")) {
    // Keyboard events need focus.
    canvas.tabIndex = 0;
  }

  const seatPoint = ({
    clientX,
    clientY,
  }: MouseEvent): { x: number; y: number } | null => {
    const seat = viewport();
    if (!seat || seat.width === 0 || seat.height === 0) {
      return null;
    }
    const rect = canvas.getBoundingClientRect();
    const x = Math.floor(((clientX - rect.left) / rect.width) * seat.width);
    const y = Math.floor(((clientY - rect.top) / rect.height) * seat.height);
    // A canvas the page doesn't show has no positions.
    if (!Number.isFinite(x) || !Number.isFinite(y)) {
      return null;
    }
    return {
      x: clamp(x, 0, seat.width - 1),
      y: clamp(y, 0, seat.height - 1),
    };
  };

  const wheelPixels = (delta: number, mode: number): number => {
    const page = viewport()?.height ?? 0;
    const scale = [1, LINE_HEIGHT, page][mode] ?? 1;
    const pixels = Math.round(delta * scale);
    return Number.isFinite(pixels) ? clamp(pixels, -I32_MAX, I32_MAX) : 0;
  };

  /** Buttons the Seat holds down, by pointer. */
  const pressed = new Map<number, Press>();
  /** Lifts a pointer's button where the event is, or where it went down. */
  const lift = (pointerId: number, event?: PointerEvent): void => {
    const press = pressed.get(pointerId);
    if (!press) {
      return;
    }
    pressed.delete(pointerId);
    if (driving()) {
      const { button, x, y } = press;
      const point = (event && seatPoint(event)) ?? { x, y };
      send({ button, kind: "pointer_up", ...point });
    }
  };

  /** Keys the Seat holds down, with the keysym each went down as. */
  const held = new Map<string, number>();
  const release = (code: string): void => {
    const keysym = held.get(code);
    if (keysym === undefined) {
      return;
    }
    held.delete(code);
    if (driving()) {
      send({ code, keysym, kind: "key_up" });
    }
  };

  const options = { signal };
  canvas.addEventListener(
    "pointermove",
    (event) => {
      const point = seatPoint(event);
      if (point && driving()) {
        send({ kind: "pointer_move", ...point });
      }
    },
    options
  );
  canvas.addEventListener(
    "pointerdown",
    (event) => {
      const button = BUTTONS[event.button];
      const point = button && driving() ? seatPoint(event) : null;
      if (!button || !point || pressed.has(event.pointerId)) {
        return;
      }
      event.preventDefault();
      canvas.focus({ preventScroll: true });
      try {
        // A drag that leaves the canvas still ends on it.
        canvas.setPointerCapture(event.pointerId);
      } catch {
        // The pointer is already gone; its `pointercancel` lifts it.
      }
      pressed.set(event.pointerId, { button, ...point });
      send({ button, kind: "pointer_down", ...point });
    },
    options
  );
  for (const type of ["pointerup", "pointercancel"] as const) {
    canvas.addEventListener(
      type,
      (event) => {
        lift(event.pointerId, event);
      },
      options
    );
  }
  canvas.addEventListener(
    "contextmenu",
    (event) => {
      if (driving()) {
        event.preventDefault();
      }
    },
    options
  );
  canvas.addEventListener(
    "wheel",
    (event) => {
      const point = seatPoint(event);
      if (!point || !driving()) {
        return;
      }
      event.preventDefault();
      const dx = wheelPixels(event.deltaX, event.deltaMode);
      const dy = wheelPixels(event.deltaY, event.deltaMode);
      if (dx !== 0 || dy !== 0) {
        send({ dx, dy, kind: "wheel", ...point });
      }
    },
    { passive: false, signal }
  );
  canvas.addEventListener(
    "keydown",
    (event) => {
      const keysym = event.isComposing ? null : keysymOf(event);
      if (keysym === null || !driving()) {
        return;
      }
      // The Seat's own key repeat handles held keys.
      event.preventDefault();
      if (!event.repeat) {
        held.set(event.code, keysym);
        send({ code: event.code, keysym, kind: "key_down" });
      }
    },
    options
  );
  canvas.addEventListener(
    "keyup",
    (event) => {
      if (held.has(event.code) && driving()) {
        event.preventDefault();
      }
      release(event.code);
    },
    options
  );
  canvas.addEventListener(
    "blur",
    () => {
      // Keys and buttons released outside the canvas would otherwise stay down.
      for (const code of held.keys()) {
        release(code);
      }
      for (const pointerId of pressed.keys()) {
        lift(pointerId);
      }
    },
    options
  );
  return () => {
    held.clear();
    pressed.clear();
  };
};
