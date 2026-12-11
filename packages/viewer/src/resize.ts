/** How long a size must hold before the Seat follows it. */
export const RESIZE_DEBOUNCE_MS = 150;

/** A size in CSS pixels. */
export interface Size {
  width: number;
  height: number;
}

/**
 * Calls `onChange` each time the screen's pixel density changes, as when the
 * page's window moves between a 1x display and a Retina one, until `signal`
 * aborts. A media query matches one density, so each change watches the
 * next one afresh. Does nothing where the browser has no `matchMedia`.
 */
const watchDensity = (onChange: () => void, signal: AbortSignal): void => {
  if (typeof matchMedia === "undefined") {
    return;
  }
  const watch = (): void => {
    matchMedia(
      `(resolution: ${globalThis.devicePixelRatio}dppx)`
    ).addEventListener(
      "change",
      () => {
        watch();
        onChange();
      },
      { once: true, signal }
    );
  };
  watch();
};

/**
 * Calls `onResize` with `element`'s CSS content size once it has held for
 * {@link RESIZE_DEBOUNCE_MS}, and again once the screen's pixel density
 * changes, until `signal` aborts. Does nothing where the browser has no
 * `ResizeObserver`.
 */
export const watchSize = (
  element: Element,
  onResize: (size: Size) => void,
  signal: AbortSignal
): void => {
  if (typeof ResizeObserver === "undefined") {
    return;
  }
  let timer: ReturnType<typeof setTimeout> | undefined;
  let latest: Size | null = null;
  const settle = (size: Size): void => {
    latest = size;
    clearTimeout(timer);
    timer = setTimeout(() => {
      onResize(size);
    }, RESIZE_DEBOUNCE_MS);
  };
  const observer = new ResizeObserver((entries) => {
    const size = entries.at(-1)?.contentRect;
    if (size) {
      settle({ height: size.height, width: size.width });
    }
  });
  observer.observe(element);
  watchDensity(() => {
    if (latest) {
      settle(latest);
    }
  }, signal);
  signal.addEventListener(
    "abort",
    () => {
      observer.disconnect();
      clearTimeout(timer);
    },
    { once: true }
  );
};
