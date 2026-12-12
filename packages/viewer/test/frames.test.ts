import { describe, expect, it } from "vite-plus/test";

import vectors from "../../../crates/hotseat-proto/testdata/frames.json" with { type: "json" };
import {
  decodeFrame,
  encodeFrame,
  MAX_DROP_PATHS,
  MAX_PAYLOAD_LENGTH,
} from "../src/frames.ts";
import { ProtocolError } from "../src/protocol-error.ts";
import type { ProtocolErrorCode } from "../src/protocol-error.ts";
import type { StreamFrame } from "../src/types.ts";

const bytes = (...values: number[]): Uint8Array => new Uint8Array(values);
const text = (value: string): Uint8Array => new TextEncoder().encode(value);
const fromHex = (hex: string): Uint8Array =>
  Uint8Array.from(hex.match(/../gu) ?? [], (pair) => Number.parseInt(pair, 16));

/**
 * The frames `hotseat-proto` encodes to the vectors in
 * crates/hotseat-proto/testdata/frames.json (its tests/frames.rs).
 */
const frames: Record<string, StreamFrame> = {
  audio: { opus: bytes(0xfc, 0xff, 0xfe), tsUs: 20_000n, type: "audio" },
  clipboard: {
    data: text("héllo 👋"),
    mime: "text/plain;charset=utf-8",
    type: "clipboard",
  },
  config: {
    audioCodec: "opus",
    mode: "observe",
    type: "config",
    videoCodec: "avc1.42E01F",
    viewport: { dpr: 1.5, height: 900, width: 1440 },
  },
  cursor_css: {
    hotX: 1,
    hotY: 2,
    image: { kind: "css", name: "text" },
    type: "cursor",
  },
  cursor_rgba: {
    hotX: 0,
    hotY: 1,
    image: {
      height: 1,
      kind: "rgba",
      pixels: bytes(255, 0, 0, 255, 0, 255, 0, 128),
      width: 2,
    },
    type: "cursor",
  },
  file_download: { path: "reports/q1.pdf", type: "file_download" },
  file_drop: {
    paths: ["a.txt", "dir/b é.png"],
    type: "file_drop",
    x: 300,
    y: 2,
  },
  input_key_down: {
    event: { code: "KeyA", keysym: 0x61, kind: "key_down" },
    type: "input",
  },
  input_key_up: {
    event: { code: "Enter", keysym: 0xff_0d, kind: "key_up" },
    type: "input",
  },
  input_pointer_down: {
    event: { button: "right", kind: "pointer_down", x: 5, y: 6 },
    type: "input",
  },
  input_pointer_move: {
    event: { kind: "pointer_move", x: 0, y: 65_535 },
    type: "input",
  },
  input_pointer_up: {
    event: { button: "middle", kind: "pointer_up", x: 5, y: 6 },
    type: "input",
  },
  input_wheel: {
    event: {
      continuous: true,
      dx: -120,
      dy: 2_147_483_647,
      kind: "wheel",
      x: 1,
      y: 1,
    },
    type: "input",
  },
  mode_with_reason: {
    actorId: "user_1",
    mode: "agent",
    reason: "MFA completed",
    type: "mode",
  },
  mode_without_reason: { actorId: "", mode: "human", type: "mode" },
  request_keyframe: { type: "request_keyframe" },
  time_zone: {
    name: "America/St_Johns",
    offsetMinutes: -150,
    type: "time_zone",
  },
  time_zone_unnamed: { name: "", offsetMinutes: 840, type: "time_zone" },
  resize: { type: "resize", viewport: { dpr: 2, height: 600, width: 800 } },
  tile: {
    height: 32,
    type: "tile",
    webp: text("RIFF\0\0\0\0WEBP"),
    width: 64,
    x: 10,
    y: 20,
  },
  video: {
    h264: bytes(0, 0, 0, 1, 0x67),
    keyframe: true,
    tsUs: 1_700_000_000_000_000n,
    type: "video",
  },
  watch_active: { active: true, type: "watch" },
  watch_inactive: { active: false, type: "watch" },
};

const vectorHex: Record<string, string> = vectors;

const cases = Object.entries(frames).map(([name, frame]) => ({
  bytes: fromHex(vectorHex[name] ?? ""),
  frame,
  name,
}));

const codeOf = (run: () => unknown): ProtocolErrorCode | undefined => {
  try {
    run();
  } catch (error) {
    if (error instanceof ProtocolError) {
      return error.code;
    }
    throw error;
  }
  return undefined;
};

const framed = (tag: number, payload: Uint8Array): Uint8Array => {
  const out = new Uint8Array(5 + payload.length);
  const view = new DataView(out.buffer);
  view.setUint8(0, tag);
  view.setUint32(1, payload.length);
  out.set(payload, 5);
  return out;
};

describe("the wire format shared with hotseat-proto", () => {
  it("has a frame for every vector", () => {
    expect(Object.keys(frames).toSorted()).toStrictEqual(
      Object.keys(vectors).toSorted()
    );
  });

  it.each(cases)(
    "encodes $name to its vector",
    ({ frame, bytes: expected }) => {
      expect(encodeFrame(frame)).toStrictEqual(expected);
    }
  );

  it.each(cases)(
    "decodes $name from its vector",
    ({ frame, bytes: encoded }) => {
      expect(decodeFrame(encoded)).toStrictEqual({
        frame,
        length: encoded.length,
      });
    }
  );
});

describe(decodeFrame, () => {
  it("reads a stream frame by frame", () => {
    const stream = new Uint8Array(
      cases.flatMap(({ bytes: encoded }) => [...encoded])
    );
    const decoded: StreamFrame[] = [];
    let offset = 0;
    while (offset < stream.length) {
      const { frame, length } = decodeFrame(stream.subarray(offset));
      decoded.push(frame);
      offset += length;
    }
    expect(decoded).toStrictEqual(cases.map(({ frame }) => frame));
  });

  it("asks for more bytes on a partial frame", () => {
    for (const { bytes: encoded } of cases) {
      for (let cut = 0; cut < encoded.length; cut += 1) {
        expect(codeOf(() => decodeFrame(encoded.subarray(0, cut)))).toBe(
          "incomplete"
        );
      }
    }
  });

  it("refuses unknown tags and oversized payloads from the header", () => {
    expect(codeOf(() => decodeFrame(bytes(0x7f, 0, 0, 0, 0)))).toBe(
      "unknown_tag"
    );
    expect(codeOf(() => decodeFrame(bytes(0x02, 0xff, 0xff, 0xff, 0xff)))).toBe(
      "payload_too_large"
    );
  });

  it.each([
    { code: "truncated", payload: bytes(0, 1, 0, 1, 0), tag: 0x11 },
    {
      code: "trailing_bytes",
      payload: bytes(0, 1, 0, 1, 0x3f, 0x80, 0, 0, 9),
      tag: 0x11,
    },
    {
      code: "invalid_value",
      payload: bytes(0, 1, 0, 1, 0, 0, 0, 0),
      tag: 0x11,
    },
    {
      code: "invalid_value",
      payload: bytes(0, 1, 0, 1, 0x7f, 0xc0, 0, 0),
      tag: 0x11,
    },
    { code: "invalid_value", payload: bytes(3, 0, 0, 0), tag: 0x20 },
    { code: "invalid_value", payload: bytes(0, 0, 0, 2), tag: 0x20 },
    { code: "invalid_utf8", payload: bytes(0, 0, 2, 0xff, 0xfe, 0), tag: 0x20 },
    {
      code: "invalid_value",
      payload: bytes(0, 0, 0, 0, 0, 0, 0, 0, 2),
      tag: 0x03,
    },
    {
      code: "invalid_value",
      payload: bytes(1, 0, 0, 0, 0, 0, 2, 0, 2, 0, 0, 0),
      tag: 0x04,
    },
    { code: "invalid_value", payload: bytes(0x7f), tag: 0x10 },
    { code: "invalid_value", payload: bytes(0x02, 0, 0, 0, 0, 3), tag: 0x10 },
    { code: "invalid_value", payload: bytes(0, 0, 0, 0, 0, 0), tag: 0x12 },
    { code: "invalid_value", payload: bytes(0, 0, 0, 0, 0, 65), tag: 0x12 },
    {
      code: "truncated",
      payload: bytes(0, 0, 0, 0, 0, 2, 0, 1, 0x61),
      tag: 0x12,
    },
    { code: "truncated", payload: bytes(0, 0, 1), tag: 0x14 },
    {
      code: "invalid_value",
      payload: bytes(0, 3, 0x2e, 0x2e, 0x2f, 0, 0),
      tag: 0x14,
    },
    { code: "invalid_value", payload: bytes(0, 0, 0xfc, 0x7c), tag: 0x14 },
  ] as const)(
    "refuses malformed payload $payload of tag $tag",
    ({ tag, payload, code }) => {
      expect(codeOf(() => decodeFrame(framed(tag, payload)))).toBe(code);
    }
  );
});

describe(encodeFrame, () => {
  it("refuses values outside their wire type", () => {
    expect(
      codeOf(() =>
        encodeFrame({
          type: "resize",
          viewport: { dpr: 1, height: 1, width: 65_536 },
        })
      )
    ).toBe("invalid_value");
    expect(
      codeOf(() =>
        encodeFrame({
          type: "resize",
          viewport: { dpr: Number.NaN, height: 1, width: 1 },
        })
      )
    ).toBe("invalid_value");
    expect(
      codeOf(() =>
        encodeFrame({
          type: "resize",
          viewport: { dpr: 0, height: 1, width: 1 },
        })
      )
    ).toBe("invalid_value");
    expect(
      codeOf(() =>
        encodeFrame({
          event: {
            continuous: false,
            dx: 0.5,
            dy: 0,
            kind: "wheel",
            x: 0,
            y: 0,
          },
          type: "input",
        })
      )
    ).toBe("invalid_value");
    expect(
      codeOf(() => encodeFrame({ opus: bytes(), tsUs: -1n, type: "audio" }))
    ).toBe("invalid_value");
  });

  it("refuses strings longer than their prefix and oversized payloads", () => {
    expect(
      codeOf(() =>
        encodeFrame({
          actorId: "a".repeat(65_536),
          mode: "agent",
          type: "mode",
        })
      )
    ).toBe("field_too_long");
    expect(
      codeOf(() =>
        encodeFrame({
          data: new Uint8Array(MAX_PAYLOAD_LENGTH),
          mime: "",
          type: "clipboard",
        })
      )
    ).toBe("payload_too_large");
  });

  it("refuses drops of no or too many paths", () => {
    for (const count of [0, MAX_DROP_PATHS + 1]) {
      expect(
        codeOf(() =>
          encodeFrame({
            paths: Array.from({ length: count }, () => "a"),
            type: "file_drop",
            x: 0,
            y: 0,
          })
        )
      ).toBe("invalid_value");
    }
  });

  it("refuses a time zone that is no zone's", () => {
    for (const [name, offsetMinutes] of [
      ["../etc/passwd", 0],
      ["Europe//Amsterdam", 0],
      ["Europe/Zürich", 0],
      ["A".repeat(65), 0],
      ["UTC", 841],
      ["", -841],
    ] as const) {
      expect(
        codeOf(() => encodeFrame({ name, offsetMinutes, type: "time_zone" }))
      ).toBe("invalid_value");
    }
  });

  it("refuses RGBA cursor pixels that don't match its size", () => {
    expect(
      codeOf(() =>
        encodeFrame({
          hotX: 0,
          hotY: 0,
          image: { height: 2, kind: "rgba", pixels: bytes(0), width: 2 },
          type: "cursor",
        })
      )
    ).toBe("invalid_value");
  });
});
