import { afterEach, describe, expect, it, vi } from "vite-plus/test";
import type { Mock } from "vite-plus/test";

import { Painter } from "../src/painter.ts";
import { stub2dContext } from "./fake-media.ts";

/** A painter that has painted one picture over its canvas. */
const painted = (
  width: number,
  height: number
): { canvas: HTMLCanvasElement; painter: Painter } => {
  const canvas = document.createElement("canvas");
  canvas.width = width;
  canvas.height = height;
  const painter = new Painter(canvas);
  painter.hold()({
    close: vi.fn<() => void>(),
    draw: vi.fn<() => void>(),
    whole: true,
  });
  return { canvas, painter };
};

/** A picture over the whole canvas that notes being painted and closed. */
const picture = (): {
  close: Mock<() => void>;
  draw: Mock<() => void>;
  whole: boolean;
} => ({
  close: vi.fn<() => void>(),
  draw: vi.fn<() => void>(),
  whole: true,
});

/** The canvases made from now on, as far as `made()` is called. */
const madeCanvases = (): (() => HTMLCanvasElement[]) => {
  const create = vi.spyOn(document, "createElement");
  return () =>
    create.mock.results.flatMap(({ value }: { value: unknown }) =>
      value instanceof HTMLCanvasElement ? [value] : []
    );
};

describe(Painter, () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("paints at once, then holds what comes ready until the next display frame", () => {
    vi.useFakeTimers({ toFake: ["requestAnimationFrame"] });
    const canvas2d = stub2dContext();
    try {
      const painter = new Painter(document.createElement("canvas"));
      const [first, superseded, newest, next] = [
        picture(),
        picture(),
        picture(),
        picture(),
      ];
      for (const shown of [first, superseded, newest]) {
        painter.hold()(shown);
      }
      const drawn = (): boolean[] =>
        [first, superseded, newest, next].map(
          ({ draw }) => draw.mock.calls.length > 0
        );
      expect(drawn()).toStrictEqual([true, false, false, false]);
      // Superseded whole-canvas picture is closed immediately, before rAF fires.
      expect(
        [first, superseded, newest].map(({ close }) => close.mock.calls.length)
      ).toStrictEqual([1, 1, 0]);

      vi.advanceTimersToNextFrame();
      // The screen never showed the picture a newer one replaced.
      expect(drawn()).toStrictEqual([true, false, true, false]);
      expect(
        [first, superseded, newest].map(({ close }) => close.mock.calls.length)
      ).toStrictEqual([1, 1, 1]);

      // A frame that painted nothing holds nothing back.
      vi.advanceTimersToNextFrame();
      painter.hold()(next);
      expect(drawn()).toStrictEqual([true, false, true, true]);
    } finally {
      canvas2d.restore();
      vi.useRealTimers();
    }
  });

  it("cancels a pending animation frame on clear so the next picture paints at once", () => {
    vi.useFakeTimers({ toFake: ["requestAnimationFrame"] });
    const canvas2d = stub2dContext();
    try {
      const painter = new Painter(document.createElement("canvas"));
      const [first, afterClear] = [picture(), picture()];
      painter.hold()(first);
      painter.clear();
      painter.hold()(afterClear);
      expect(afterClear.draw).toHaveBeenCalledOnce();
    } finally {
      canvas2d.restore();
      vi.useRealTimers();
    }
  });

  it("paints without throwing when defaultView has no requestAnimationFrame", () => {
    const canvas2d = stub2dContext();
    const view = document.defaultView;
    const saved = view
      ? Object.getOwnPropertyDescriptor(view, "requestAnimationFrame")
      : undefined;
    try {
      if (view) {
        Object.defineProperty(view, "requestAnimationFrame", {
          configurable: true,
          value: undefined,
        });
      }
      const painter = new Painter(document.createElement("canvas"));
      const shown = picture();
      painter.hold()(shown);
      expect(shown.draw).toHaveBeenCalledOnce();
    } finally {
      if (view && saved) {
        Object.defineProperty(view, "requestAnimationFrame", saved);
      }
      canvas2d.restore();
    }
  });

  it("copies nothing to or from a canvas with no pixels", () => {
    const canvas2d = stub2dContext();
    try {
      const { canvas, painter } = painted(800, 600);
      painter.resize(0, 0);
      expect([canvas.width, canvas.height]).toStrictEqual([0, 0]);
      painter.resize(800, 600);
      expect([canvas.width, canvas.height]).toStrictEqual([800, 600]);
      expect(canvas2d.drawImage).not.toHaveBeenCalled();
    } finally {
      canvas2d.restore();
    }
  });

  it("still resizes, and lets go of its copy, when copying throws", () => {
    const canvas2d = stub2dContext();
    try {
      const { canvas, painter } = painted(800, 600);
      const made = madeCanvases();
      canvas2d.drawImage.mockImplementation(() => {
        throw new DOMException("tainted", "SecurityError");
      });
      painter.resize(1600, 1200);
      expect([canvas.width, canvas.height]).toStrictEqual([1600, 1200]);

      // Read, but not painted back.
      canvas2d.drawImage.mockReturnValueOnce();
      painter.resize(400, 300);
      expect([canvas.width, canvas.height]).toStrictEqual([400, 300]);
      expect(canvas2d.drawImage).toHaveBeenCalledTimes(3);
      expect(made()).toHaveLength(2);
      for (const copy of made()) {
        expect(copy).toMatchObject({ height: 0, width: 0 });
      }
    } finally {
      canvas2d.restore();
    }
  });
});
