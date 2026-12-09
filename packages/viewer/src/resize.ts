/** How long the canvas's size must hold before the Seat follows it. */
export const RESIZE_DEBOUNCE_MS = 150;

/** A size in CSS pixels. */
export interface Size {
  width: number;
  height: number;
}

/**
 * Calls `onResize` with the canvas's CSS content size once it has held for
 * {@link RESIZE_DEBOUNCE_MS}, until `signal` aborts. Does nothing where the
 * browser has no `ResizeObserver`.
 */
export const watchSize = (
  canvas: HTMLCanvasElement,
  onResize: (size: Size) => void,
  signal: AbortSignal
): void => {
  if (typeof ResizeObserver === "undefined") {
    return;
  }
  let timer: ReturnType<typeof setTimeout> | undefined;
  const observer = new ResizeObserver((entries) => {
    const size = entries.at(-1)?.contentRect;
    if (!size) {
      return;
    }
    const { width, height } = size;
    clearTimeout(timer);
    timer = setTimeout(() => {
      onResize({ height, width });
    }, RESIZE_DEBOUNCE_MS);
  });
  observer.observe(canvas);
  signal.addEventListener(
    "abort",
    () => {
      observer.disconnect();
      clearTimeout(timer);
    },
    { once: true }
  );
};
