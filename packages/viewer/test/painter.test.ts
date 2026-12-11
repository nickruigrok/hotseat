import { afterEach, describe, expect, it, vi } from "vite-plus/test";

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
