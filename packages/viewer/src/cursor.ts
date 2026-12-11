import type { CursorImage, StreamFrame } from "./types.ts";

/**
 * The CSS cursor keywords a Seat may name. The name comes from the Seat, so
 * anything else is refused rather than written into the canvas's style.
 */
const CSS_CURSORS: ReadonlySet<string> = new Set([
  "alias",
  "all-scroll",
  "auto",
  "cell",
  "col-resize",
  "context-menu",
  "copy",
  "crosshair",
  "default",
  "e-resize",
  "ew-resize",
  "grab",
  "grabbing",
  "help",
  "move",
  "n-resize",
  "ne-resize",
  "nesw-resize",
  "no-drop",
  "none",
  "not-allowed",
  "ns-resize",
  "nw-resize",
  "nwse-resize",
  "pointer",
  "progress",
  "row-resize",
  "s-resize",
  "se-resize",
  "sw-resize",
  "text",
  "vertical-text",
  "w-resize",
  "wait",
  "zoom-in",
  "zoom-out",
]);

const FALLBACK_CURSOR = "default";

/** The largest cursor image side browsers show; larger ones aren't drawn. */
const MAX_CURSOR_SIZE = 128;

const clamp = (value: number, max: number): number =>
  Math.min(Math.max(value, 0), max);

/** Where RGBA cursors are drawn to be made PNGs, made once per document. */
const scratches = new WeakMap<Document, HTMLCanvasElement>();

/** An RGBA bitmap as a PNG `url(…)` cursor, or `null` if it can't be drawn. */
const bitmapCursor = (
  frame: Extract<StreamFrame, { type: "cursor" }>,
  image: Extract<CursorImage, { kind: "rgba" }>
): string | null => {
  const { width, height, pixels } = image;
  if (width === 0 || height === 0) {
    return "none";
  }
  if (width > MAX_CURSOR_SIZE || height > MAX_CURSOR_SIZE) {
    return null;
  }
  let canvas = scratches.get(document);
  if (!canvas) {
    canvas = document.createElement("canvas");
    scratches.set(document, canvas);
  }
  // Sizing it clears it, even to the size it has.
  canvas.width = width;
  canvas.height = height;
  const context = canvas.getContext("2d");
  if (!context) {
    return null;
  }
  context.putImageData(
    new ImageData(new Uint8ClampedArray(pixels), width, height),
    0,
    0
  );
  const hotX = clamp(frame.hotX, width - 1);
  const hotY = clamp(frame.hotY, height - 1);
  // The keyword after the image is what browsers show when they refuse it,
  // such as an image larger than they allow.
  return `url(${canvas.toDataURL("image/png")}) ${hotX} ${hotY}, auto`;
};

/** The CSS `cursor` value for a Seat's cursor frame. */
export const cursorStyle = (
  frame: Extract<StreamFrame, { type: "cursor" }>
): string => {
  const { image } = frame;
  if (image.kind === "css") {
    return CSS_CURSORS.has(image.name) ? image.name : FALLBACK_CURSOR;
  }
  return bitmapCursor(frame, image) ?? FALLBACK_CURSOR;
};
