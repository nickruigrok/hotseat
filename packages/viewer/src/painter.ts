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
