/** A decoded picture waiting to be painted. */
export interface Picture {
  /** Whether it covers the whole canvas, so nothing before it shows. */
  readonly whole: boolean;
  /** Paints it on `context`. */
  draw: (context: CanvasRenderingContext2D) => void;
  /** Lets go of what it holds, painted or not. */
  close: () => void;
}

/**
 * Fills the place a frame holds with its picture, or with nothing when it
 * didn't decode.
 */
export type Fill = (picture: Picture | null) => void;

/** A frame's place in line: its picture, once it has one. */
interface Place {
  /** `undefined` while it decodes, `null` when there is nothing to paint. */
  picture: Picture | null | undefined;
  /** False once painted, dropped or cleared: a late picture is closed. */
  open: boolean;
}

/**
 * Paints the stream's pictures in the order their frames arrived, though
 * they decode at once and finish in any order: a tile that decodes quickly
 * never shows under an older one that finishes later. Once a picture over
 * the whole canvas is ready, every one before it is dropped unpainted, even
 * those still decoding.
 */
export class Painter {
  readonly #canvas: HTMLCanvasElement;
  #context: CanvasRenderingContext2D | null = null;
  #line: Place[] = [];
  /** Whether anything was painted, so resizing has a picture to keep. */
  #painted = false;

  constructor(canvas: HTMLCanvasElement) {
    this.#canvas = canvas;
  }

  /** Holds the place of a frame that just arrived, to fill once it decodes. */
  hold(): Fill {
    const place: Place = { open: true, picture: undefined };
    this.#line.push(place);
    return (picture) => {
      if (!place.open || place.picture !== undefined) {
        picture?.close();
        return;
      }
      place.picture = picture;
      this.#paint();
    };
  }

  /**
   * Gives the canvas `width` by `height` pixels. Sizing a canvas blanks it,
   * so what it showed is stretched over the new size until the new screen's
   * first picture paints over it, rather than flashing empty.
   */
  resize(width: number, height: number): void {
    const canvas = this.#canvas;
    const context = this.#painted ? this.#context2d() : null;
    const before = context && width > 0 && height > 0 ? snapshot(canvas) : null;
    canvas.width = width;
    canvas.height = height;
    if (!(context && before)) {
      return;
    }
    try {
      context.drawImage(before, 0, 0, width, height);
    } catch {
      // A copy that can't be painted leaves the canvas blank until the new
      // screen's first picture paints it.
    } finally {
      release(before);
    }
  }

  /** Drops every picture waiting, as for a new screen. */
  clear(): void {
    const line = this.#line;
    this.#line = [];
    for (const place of line) {
      place.open = false;
      place.picture?.close();
    }
  }

  /** Paints the pictures ready at the head of the line. */
  #paint(): void {
    const whole = this.#line.findLastIndex(
      ({ picture }) => picture?.whole === true
    );
    for (const place of this.#line.splice(0, Math.max(whole, 0))) {
      place.open = false;
      place.picture?.close();
    }
    const waiting = this.#line.findIndex(
      ({ picture }) => picture === undefined
    );
    const ready = this.#line.splice(
      0,
      waiting === -1 ? this.#line.length : waiting
    );
    const context = ready.length > 0 ? this.#context2d() : null;
    for (const place of ready) {
      place.open = false;
      const { picture } = place;
      try {
        if (picture && context) {
          picture.draw(context);
          this.#painted = true;
        }
      } catch {
        // A picture that fails to paint is skipped; the next one over its
        // area repaints it.
      } finally {
        picture?.close();
      }
    }
  }

  /**
   * The canvas's 2D context, opaque and drawn straight to the screen where
   * the browser can, which spares it blending the page under the canvas.
   */
  #context2d(): CanvasRenderingContext2D | null {
    this.#context ??=
      this.#canvas.getContext("2d", { alpha: false, desynchronized: true }) ??
      this.#canvas.getContext("2d");
    return this.#context;
  }
}

/**
 * Lets go of `canvas`'s pixels at once, rather than when it is collected:
 * resizing step by step, as a window is dragged, would otherwise hold a
 * screen's worth for each step.
 */
const release = (canvas: HTMLCanvasElement): void => {
  canvas.width = 0;
  canvas.height = 0;
};

/**
 * A copy of what `canvas` shows, or `null` when it shows nothing or can't
 * be read.
 */
const snapshot = (canvas: HTMLCanvasElement): HTMLCanvasElement | null => {
  if (canvas.width === 0 || canvas.height === 0) {
    return null;
  }
  const copy = canvas.ownerDocument.createElement("canvas");
  copy.width = canvas.width;
  copy.height = canvas.height;
  try {
    const context = copy.getContext("2d");
    if (context) {
      context.drawImage(canvas, 0, 0);
      return copy;
    }
  } catch {
    // A canvas that can't be read has nothing to keep.
  }
  release(copy);
  return null;
};
