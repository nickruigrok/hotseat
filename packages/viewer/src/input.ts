import { keysymOf } from "./keysym.ts";
import { pasteKey } from "./transfer.ts";
import type { SeatPoint } from "./transfer.ts";
import type { InputEvent, MouseButton, Viewport } from "./types.ts";

/** The Seat's buttons by DOM `MouseEvent.button`, with their `buttons` bit. */
const BUTTONS: readonly { name: MouseButton; bit: number }[] = [
  { bit: 1, name: "left" },
  { bit: 4, name: "middle" },
  { bit: 2, name: "right" },
];
const NONE: ReadonlySet<MouseButton> = new Set();

/** The Seat's buttons held in a DOM `MouseEvent.buttons` bit field. */
const buttonsOf = (buttons: number): ReadonlySet<MouseButton> =>
  new Set(
    BUTTONS.flatMap(({ bit, name }) =>
      Math.floor(buttons / bit) % 2 === 1 ? [name] : []
    )
  );

/** Pixels per wheel line, for browsers that scroll by lines. */
const LINE_HEIGHT = 16;
const I32_MAX = 0x7f_ff_ff_ff;

const clamp = (value: number, min: number, max: number): number =>
  Math.min(Math.max(value, min), max);

/**
 * Where a pointer event is on the Seat's screen `seat`, scaled from the
 * canvas's box and kept on the screen; `null` while either has no size.
 */
export const seatPoint = (
  canvas: HTMLCanvasElement,
  seat: Viewport | null,
  { clientX, clientY }: MouseEvent
): SeatPoint | null => {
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

export interface InputOptions {
  /** Whether input goes to the Seat: only while a person drives it. */
  driving: () => boolean;
  /** The Seat's screen, which pointer positions are scaled to. */
  viewport: () => Viewport | null;
  send: (event: InputEvent) => void;
  /** Removes every listener when aborted. */
  signal: AbortSignal;
}

/** What {@link forwardInput} gives back about the input it forwards. */
export interface ForwardedInput {
  /** Forgets the keys and buttons held, once the person stops driving. */
  forget: () => void;
  /** Whether the person holds Control down on the Seat. */
  controlHeld: () => boolean;
  /** Sends the movement queued for the next frame now, before other input. */
  flush: () => void;
}

/** Movement waiting for the next frame: the latest move, or the wheel's sum. */
type Queued = Extract<InputEvent, { kind: "pointer_move" | "wheel" }>;

/** The buttons the Seat holds down for a pointer, and where it last was. */
interface Press {
  buttons: ReadonlySet<MouseButton>;
  x: number;
  y: number;
}

/**
 * Forwards the canvas's pointer, wheel and keyboard events to the Seat while
 * a person drives it, and leaves them to the page otherwise. Pointer moves
 * and wheel turns go at most once an animation frame, the latest move or
 * the wheel's sum, so a fast pointer can't flood the Seat; any other event
 * sends them first, keeping the order. Forgetting the keys and buttons held
 * is for when the person stops driving: the Seat releases them itself then.
 */
export const forwardInput = (
  canvas: HTMLCanvasElement,
  { driving, viewport, send, signal }: InputOptions
): ForwardedInput => {
  if (!canvas.hasAttribute("tabindex")) {
    // Keyboard events need focus.
    canvas.tabIndex = 0;
  }

  const pointOf = (event: MouseEvent): SeatPoint | null =>
    seatPoint(canvas, viewport(), event);

  const view = canvas.ownerDocument.defaultView;
  let queued: Queued | null = null;
  let frame: number | null = null;
  /** Drops the queued movement and its frame. */
  const drop = (): void => {
    if (frame !== null) {
      view?.cancelAnimationFrame(frame);
      frame = null;
    }
    queued = null;
  };
  /** Sends the queued movement now. */
  const flush = (): void => {
    const event = queued;
    drop();
    if (
      !event ||
      (event.kind === "wheel" && event.dx === 0 && event.dy === 0)
    ) {
      return;
    }
    send(event);
  };
  /** Sends `event` after the movement before it. */
  const sendNext = (event: InputEvent): void => {
    flush();
    send(event);
  };
  /**
   * Queues a move or a wheel turn for the next frame: a move replaces the
   * one before it, a turn adds to the one before it, and either sends the
   * other kind first.
   */
  const enqueue = (event: Queued): void => {
    if (queued?.kind === "wheel" && event.kind === "wheel") {
      queued = {
        ...event,
        dx: clamp(queued.dx + event.dx, -I32_MAX, I32_MAX),
        dy: clamp(queued.dy + event.dy, -I32_MAX, I32_MAX),
      };
    } else {
      if (queued?.kind !== event.kind) {
        flush();
      }
      queued = event;
    }
    if (view) {
      frame ??= view.requestAnimationFrame(flush);
    } else {
      flush();
    }
  };
  signal.addEventListener("abort", drop, { once: true });

  const wheelPixels = (delta: number, mode: number): number => {
    const page = viewport()?.height ?? 0;
    const scale = [1, LINE_HEIGHT, page][mode] ?? 1;
    const pixels = Math.round(delta * scale);
    return Number.isFinite(pixels) ? clamp(pixels, -I32_MAX, I32_MAX) : 0;
  };

  /** Buttons the Seat holds down, by pointer. */
  const pressed = new Map<number, Press>();
  /**
   * Presses and lifts a pointer's buttons to match `buttons`, at `point`.
   * Browsers fire `pointerdown` and `pointerup` only for the first button
   * down and the last one up; the buttons between change on `pointermove`.
   */
  const press = (
    pointerId: number,
    buttons: ReadonlySet<MouseButton>,
    point: { x: number; y: number }
  ): void => {
    const { x, y } = point;
    const before = pressed.get(pointerId)?.buttons ?? NONE;
    if (buttons.size === 0) {
      pressed.delete(pointerId);
    } else {
      pressed.set(pointerId, { buttons, x, y });
    }
    if (!driving()) {
      return;
    }
    for (const { name } of BUTTONS) {
      if (before.has(name) !== buttons.has(name)) {
        const kind = buttons.has(name) ? "pointer_down" : "pointer_up";
        sendNext({ button: name, kind, x, y });
      }
    }
  };
  /** Lifts a pointer's buttons where the event is, or where it last was. */
  const lift = (pointerId: number, event?: PointerEvent): void => {
    const last = pressed.get(pointerId);
    if (last) {
      press(pointerId, NONE, (event && pointOf(event)) ?? last);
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
      sendNext({ code, keysym, kind: "key_up" });
    }
  };

  const options = { signal };
  canvas.addEventListener(
    "pointermove",
    (event) => {
      const point = pointOf(event);
      if (!point || !driving()) {
        return;
      }
      enqueue({ kind: "pointer_move", ...point });
      // Only a pointer that went down on the canvas: one pressed elsewhere
      // and dragged in presses nothing.
      if (pressed.has(event.pointerId)) {
        press(event.pointerId, buttonsOf(event.buttons), point);
      }
    },
    options
  );
  canvas.addEventListener(
    "pointerdown",
    (event) => {
      const button = BUTTONS[event.button];
      const point = button && driving() ? pointOf(event) : null;
      const before = pressed.get(event.pointerId)?.buttons ?? NONE;
      if (!button || !point || before.has(button.name)) {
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
      press(event.pointerId, new Set([...before, button.name]), point);
    },
    options
  );
  // `pointerup` ends the pointer's presses: lifting every button keeps each
  // press paired with a release once pointer capture ends.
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
      const point = pointOf(event);
      if (!point || !driving()) {
        return;
      }
      event.preventDefault();
      const dx = wheelPixels(event.deltaX, event.deltaMode);
      const dy = wheelPixels(event.deltaY, event.deltaMode);
      if (dx !== 0 || dy !== 0) {
        enqueue({ dx, dy, kind: "wheel", ...point });
      }
    },
    { passive: false, signal }
  );
  canvas.addEventListener(
    "keydown",
    (event) => {
      const keysym = event.isComposing ? null : keysymOf(event);
      // A paste is the page's to read first: it presses Control+V itself.
      if (keysym === null || !driving() || pasteKey(event) !== null) {
        return;
      }
      // The Seat's own key repeat handles held keys.
      event.preventDefault();
      if (!event.repeat) {
        held.set(event.code, keysym);
        sendNext({ code: event.code, keysym, kind: "key_down" });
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
  // Keys and buttons released outside the canvas, or in another window,
  // would otherwise stay down.
  const releaseAll = (): void => {
    for (const code of held.keys()) {
      release(code);
    }
    for (const pointerId of pressed.keys()) {
      lift(pointerId);
    }
  };
  canvas.addEventListener("blur", releaseAll, options);
  const page = canvas.ownerDocument;
  page.defaultView?.addEventListener("blur", releaseAll, options);
  page.addEventListener(
    "visibilitychange",
    () => {
      if (page.hidden) {
        releaseAll();
      }
    },
    options
  );
  return {
    controlHeld: () => held.has("ControlLeft") || held.has("ControlRight"),
    flush,
    forget: () => {
      held.clear();
      pressed.clear();
      drop();
    },
  };
};
