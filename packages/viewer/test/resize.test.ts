import {
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from "vite-plus/test";

import { RESIZE_DEBOUNCE_MS, watchSize } from "../src/resize.ts";
import type { Size } from "../src/resize.ts";
import { FakeResizeObserver } from "./fake-resize-observer.ts";

/** The media queries the page watched, as the browser would match them. */
const queries: (EventTarget & { media: string })[] = [];

const fakeMatchMedia = (media: string): EventTarget => {
  const query = Object.assign(new EventTarget(), { media });
  queries.push(query);
  return query;
};

/** The page's window moves to a display of another density. */
const moveToDisplay = (dpr: number): void => {
  const watched = queries.at(-1);
  vi.stubGlobal("devicePixelRatio", dpr);
  watched?.dispatchEvent(new Event("change"));
};

const watched = (): {
  sizes: Size[];
  layout: (width: number, height: number) => void;
  stop: () => void;
} => {
  const sizes: Size[] = [];
  const controller = new AbortController();
  watchSize(
    document.createElement("main"),
    (size) => {
      sizes.push(size);
    },
    controller.signal
  );
  return {
    layout: (width, height) => {
      FakeResizeObserver.made.at(-1)?.resize(width, height);
    },
    sizes,
    stop: () => {
      controller.abort();
    },
  };
};

describe("watching an element's size", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.stubGlobal("ResizeObserver", FakeResizeObserver);
    vi.stubGlobal("matchMedia", fakeMatchMedia);
    vi.stubGlobal("devicePixelRatio", 1);
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    FakeResizeObserver.made.length = 0;
    queries.length = 0;
  });

  it("tells the size again, once settled, each time the window moves to a display of another density", () => {
    const { layout, sizes } = watched();
    layout(1200, 800);
    vi.advanceTimersByTime(RESIZE_DEBOUNCE_MS);
    moveToDisplay(2);
    vi.advanceTimersByTime(RESIZE_DEBOUNCE_MS);
    moveToDisplay(1);
    vi.advanceTimersByTime(RESIZE_DEBOUNCE_MS);

    expect(sizes).toStrictEqual([
      { height: 800, width: 1200 },
      { height: 800, width: 1200 },
      { height: 800, width: 1200 },
    ]);
    expect(queries.map(({ media }) => media)).toStrictEqual([
      "(resolution: 1dppx)",
      "(resolution: 2dppx)",
      "(resolution: 1dppx)",
    ]);
  });

  it("waits for a size before telling one for a new density", () => {
    const { layout, sizes } = watched();
    moveToDisplay(2);
    vi.advanceTimersByTime(RESIZE_DEBOUNCE_MS);
    expect(sizes).toStrictEqual([]);

    layout(900, 600);
    vi.advanceTimersByTime(RESIZE_DEBOUNCE_MS);
    expect(sizes).toStrictEqual([{ height: 600, width: 900 }]);
  });

  it("stops watching the size and the density once aborted", () => {
    const { layout, sizes, stop } = watched();
    layout(1200, 800);
    vi.advanceTimersByTime(RESIZE_DEBOUNCE_MS);
    layout(1000, 700);
    stop();
    moveToDisplay(2);
    vi.advanceTimersByTime(RESIZE_DEBOUNCE_MS);

    expect(sizes).toStrictEqual([{ height: 800, width: 1200 }]);
    expect(queries).toHaveLength(1);
    expect(vi.getTimerCount()).toBe(0);
  });

  it("still follows the size where the browser has no matchMedia", () => {
    vi.stubGlobal("matchMedia", undefined);
    const { layout, sizes } = watched();
    layout(640, 480);
    vi.advanceTimersByTime(RESIZE_DEBOUNCE_MS);

    expect(sizes).toStrictEqual([{ height: 480, width: 640 }]);
  });
});
