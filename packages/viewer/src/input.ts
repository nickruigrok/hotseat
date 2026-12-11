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

/**
 * A wheel's turn in 120ths of a notch, by DOM `WheelEvent.deltaMode`, for
 * wheels that scroll by lines (three a notch) or by pages (one a notch).
 */
const NOTCH_PARTS: Readonly<Record<number, number>> = { 1: 40, 2: 120 };
/** `WheelEvent.deltaMode` for a scroll in pixels, as a touchpad's is. */
const PIXEL_MODE = 0;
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
  event: MouseEvent
): SeatPoint | null => pointIn(canvas.getBoundingClientRect(), seat, event);

/** Where a pointer event is on the Seat's screen, for a canvas at `rect`. */
const pointIn = (
  rect: DOMRect,
  seat: Viewport | null,
  { clientX, clientY }: MouseEvent
): SeatPoint | null => {
  if (!seat || seat.width === 0 || seat.height === 0) {
    return null;
  }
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
  /** Whether the person holds Shift down on the Seat. */
  shiftHeld: () => boolean;
  /** Sends the move or scroll queued for the next frame now. */
  flush: () => void;
  /**
   * Where the pointer last moved on the Seat's screen, driving or not,
   * where pasted files drop.
   */
  lastPoint: () => SeatPoint;
}

type QueuedMove = Extract<InputEvent, { kind: "pointer_move" }>;
type QueuedWheel = Extract<InputEvent, { kind: "wheel" }>;
/** A pointer move or a scroll waiting for the next frame. */
type Queued = QueuedMove | QueuedWheel;

/**
 * `next` folded into `queued` when it can stand for both: the latest move
 * in place of an earlier one, or a scroll of the same kind added to an
 * earlier one, at the latest point. `null` when they can't fold.
 */
const fold = (queued: Queued, next: Queued): Queued | null => {
  if (queued.kind === "pointer_move" && next.kind === "pointer_move") {
    return next;
  }
  if (
    queued.kind === "wheel" &&
    next.kind === "wheel" &&
    queued.continuous === next.continuous
  ) {
    return {
      ...next,
      dx: clamp(queued.dx + next.dx, -I32_MAX, I32_MAX),
      dy: clamp(queued.dy + next.dy, -I32_MAX, I32_MAX),
    };
  }
  return null;
};

/** The buttons the Seat holds down for a pointer, and where it last was. */
interface Press {
  buttons: ReadonlySet<MouseButton>;
  x: number;
  y: number;
}

/**
 * Forwards the canvas's pointer, wheel and keyboard events to the Seat while
 * a person drives it, and leaves them to the page otherwise. The first
 * pointer move or scroll goes at once; those that follow within the same
 * animation frame wait for its end, as the latest move or the sum of the
 * frame's scrolls, so a fast pointer or a touchpad's momentum can't flood
 * the Seat and a gesture starts without a frame's delay. Anything else
 * sends what is queued first, keeping the order. Forgetting the keys and
 * buttons held is for when the person stops driving: the Seat releases them
 * itself then.
 */
export const forwardInput = (
  canvas: HTMLCanvasElement,
  { driving, viewport, send, signal }: InputOptions
): ForwardedInput => {
  if (!canvas.hasAttribute("tabindex")) {
    // Keyboard events need focus.
    canvas.tabIndex = 0;
  }

  const view = canvas.ownerDocument.defaultView;
  let queued: Queued | null = null;
  /** The frame that ends the current one's quiet time, while one is armed. */
  let frame: number | null = null;
  /**
   * The canvas's box, kept while a frame is armed: a fast pointer or a
   * touchpad sends many events a frame, and the box may move or change size
   * between frames without an event of its own to say so.
   */
  let box: DOMRect | null = null;
  const boxOf = (): DOMRect => {
    const read = box ?? canvas.getBoundingClientRect();
    if (frame !== null) {
      box = read;
    }
    return read;
  };
  const pointOf = (event: MouseEvent): SeatPoint | null =>
    pointIn(boxOf(), viewport(), event);
  let lastMove: SeatPoint = { x: 0, y: 0 };
  /** Drops the queued movement and its frame. */
  const drop = (): void => {
    box = null;
    if (frame !== null) {
      view?.cancelAnimationFrame(frame);
      frame = null;
    }
    queued = null;
  };
  /** Sends the queued move, if any, keeping the frame armed. */
  const sendQueued = (): void => {
    const event = queued;
    queued = null;
    if (event && driving()) {
      send(event);
    }
  };
  /** Sends the queued move now, and lets the next one go at once. */
  const flush = (): void => {
    sendQueued();
    drop();
  };
  /** Sends `event` after the move before it. */
  const sendNext = (event: InputEvent): void => {
    flush();
    send(event);
  };
  /**
   * Ends a frame: what was queued during it goes now and starts another;
   * with nothing queued, the next move or scroll goes at once.
   */
  const tick = (): void => {
    frame = null;
    box = null;
    if (!queued) {
      return;
    }
    sendQueued();
    // Sending may have ended the connection, or the driving.
    if (view && !signal.aborted && driving()) {
      frame = view.requestAnimationFrame(tick);
    }
  };
  /**
   * Sends a move or scroll at once when no frame is armed, then arms one;
   * within that frame, queues it, folded into the one queued when it can
   * be, else after sending that one.
   */
  const enqueue = (event: Queued): void => {
    if (!view) {
      send(event);
      return;
    }
    if (frame === null) {
      send(event);
      frame = view.requestAnimationFrame(tick);
      return;
    }
    const folded = queued && fold(queued, event);
    if (!folded) {
      sendQueued();
    }
    queued = folded ?? event;
    if (queued.kind === "wheel" && queued.dx === 0 && queued.dy === 0) {
      // Scrolls that cancel out move nothing.
      queued = null;
    }
  };
  signal.addEventListener("abort", drop, { once: true });

  /**
   * What a scroll has moved and not yet sent, in its own units: a touchpad
   * gives fractions of a pixel, which add up to whole ones. A scroll of the
   * other kind starts afresh.
   */
  const rest = { continuous: false, x: 0, y: 0 };
  /** The whole units of `delta` and what was left over, to send now. */
  const whole = (axis: "x" | "y", delta: number): number => {
    const total = rest[axis] + (Number.isFinite(delta) ? delta : 0);
    const units = clamp(Math.trunc(total), -I32_MAX, I32_MAX);
    rest[axis] = total - units;
    return units;
  };
  /**
   * A touchpad scrolls in pixels, scaled to the Seat's screen so its page
   * moves with the fingers; a wheel in 120ths of a notch.
   */
  const scroll = (event: WheelEvent, point: SeatPoint, width: number): void => {
    const continuous = event.deltaMode === PIXEL_MODE;
    if (continuous !== rest.continuous) {
      Object.assign(rest, { continuous, x: 0, y: 0 });
    }
    const seat = viewport();
    const scale = continuous
      ? (seat?.width ?? width) / width
      : (NOTCH_PARTS[event.deltaMode] ?? 0);
    const dx = whole("x", event.deltaX * scale);
    const dy = whole("y", event.deltaY * scale);
    if (dx !== 0 || dy !== 0) {
      enqueue({ continuous, dx, dy, kind: "wheel", ...point });
    }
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
      lastMove = point ?? lastMove;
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
      const rect = boxOf();
      const point = pointIn(rect, viewport(), event);
      if (!point || !driving()) {
        return;
      }
      event.preventDefault();
      scroll(event, point, rect.width);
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
  // would otherwise stay down, and a queued scroll would wait until the
  // tab resumes animation frames.
  const releaseAll = (): void => {
    flush();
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
    lastPoint: () => lastMove,
    shiftHeld: () => held.has("ShiftLeft") || held.has("ShiftRight"),
    forget: () => {
      held.clear();
      pressed.clear();
      Object.assign(rest, { x: 0, y: 0 });
      drop();
    },
  };
};
