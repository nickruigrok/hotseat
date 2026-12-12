/**
 * The binary frames of a Seat's live stream, byte for byte as
 * `hotseat-proto` (crates/hotseat-proto/src/frame.rs) reads and writes them.
 *
 * Every frame is `[u8 tag][u32 payload length][payload]`. Integers are
 * big-endian, `f32` is IEEE 754 big-endian, booleans are one byte, strings
 * are a `u16` byte length followed by UTF-8, and an optional string is a
 * presence byte followed by the string. A frame's last field may be raw
 * bytes, which run to the end of the payload.
 *
 * Decoders read each field into a local first: object literal keys are
 * sorted, so reading inside one would read fields out of wire order.
 */
import { ProtocolError } from "./protocol-error.ts";
import { Reader } from "./reader.ts";
import type {
  InputEvent,
  MouseButton,
  SeatMode,
  StreamFrame,
} from "./types.ts";
import { unreachable } from "./unreachable.ts";
import { HEADER_LENGTH, Writer } from "./writer.ts";

/** The largest payload a frame may carry: 16 MiB. */
export const MAX_PAYLOAD_LENGTH = 16 * 1024 * 1024;

/** The most paths one `file_drop` frame carries. */
export const MAX_DROP_PATHS = 64;

/** The longest time zone name, in bytes. */
export const MAX_TIME_ZONE_NAME_LENGTH = 64;

/** The farthest a time zone's offset is from UTC, in minutes either way. */
export const MAX_TIME_ZONE_OFFSET_MINUTES = 14 * 60;

/** Each frame type's tag, its first byte. */
export const FRAME_TAGS = {
  audio: 0x06,
  clipboard: 0x05,
  config: 0x01,
  cursor: 0x04,
  file_download: 0x07,
  file_drop: 0x12,
  input: 0x10,
  mode: 0x20,
  request_keyframe: 0x13,
  resize: 0x11,
  tile: 0x02,
  time_zone: 0x14,
  video: 0x03,
  watch: 0x15,
} as const satisfies Record<StreamFrame["type"], number>;

const FRAME_TYPES: readonly StreamFrame["type"][] = [
  "config",
  "tile",
  "video",
  "cursor",
  "clipboard",
  "audio",
  "file_download",
  "input",
  "resize",
  "file_drop",
  "request_keyframe",
  "time_zone",
  "watch",
  "mode",
];
const TYPES_BY_TAG = new Map<number, StreamFrame["type"]>(
  FRAME_TYPES.map((type) => [FRAME_TAGS[type], type])
);

const INPUT_KINDS = {
  key_down: 0x10,
  key_up: 0x11,
  pointer_down: 0x02,
  pointer_move: 0x01,
  pointer_up: 0x03,
  wheel: 0x04,
} as const satisfies Record<InputEvent["kind"], number>;

const INPUT_KIND_LIST: readonly InputEvent["kind"][] = [
  "pointer_move",
  "pointer_down",
  "pointer_up",
  "wheel",
  "key_down",
  "key_up",
];
const KINDS_BY_BYTE = new Map<number, InputEvent["kind"]>(
  INPUT_KIND_LIST.map((kind) => [INPUT_KINDS[kind], kind])
);

/** Wire values are the index in these lists. */
const MODES: readonly SeatMode[] = ["agent", "human", "observe"];
const BUTTONS: readonly MouseButton[] = ["left", "middle", "right"];
const CURSOR_KINDS = ["css", "rgba"] as const;

const rgbaLength = (width: number, height: number): number =>
  width * height * 4;

const invalid = (field: string): ProtocolError =>
  new ProtocolError("invalid_value", `${field} has an invalid value`);

/** A drop carries 1 to {@link MAX_DROP_PATHS} paths. */
const checkDropCount = (count: number): void => {
  if (count < 1 || count > MAX_DROP_PATHS) {
    throw invalid("path count");
  }
};

/** A segment of a time zone name, such as `Buenos_Aires` or `GMT+5`. */
const ZONE_SEGMENT = /^[\w.+-]+$/u;

/**
 * Whether `name` is an IANA time zone name, such as `Europe/Amsterdam`,
 * safe to look up as a path: ASCII letters, digits, `.`, `_`, `+` and `-`
 * in segments that are neither empty, `.` nor `..`.
 */
export const isTimeZoneName = (name: string): boolean =>
  name.length <= MAX_TIME_ZONE_NAME_LENGTH &&
  name
    .split("/")
    .every(
      (segment) =>
        segment !== "." && segment !== ".." && ZONE_SEGMENT.test(segment)
    );

/**
 * Refuses a time zone name that is neither empty nor a zone's, and an
 * offset no zone has.
 */
const checkTimeZone = (name: string, offsetMinutes: number): void => {
  if (name !== "" && !isTimeZoneName(name)) {
    throw invalid("time zone name");
  }
  if (Math.abs(offsetMinutes) > MAX_TIME_ZONE_OFFSET_MINUTES) {
    throw invalid("time zone offset");
  }
};

const encodeCursor = (
  frame: Extract<StreamFrame, { type: "cursor" }>,
  w: Writer
): void => {
  const { image } = frame;
  w.u8(CURSOR_KINDS.indexOf(image.kind), "cursor kind");
  w.u16(frame.hotX, "hotX");
  w.u16(frame.hotY, "hotY");
  if (image.kind === "css") {
    w.str(image.name, "cursor name");
    return;
  }
  if (image.pixels.length !== rgbaLength(image.width, image.height)) {
    throw invalid("cursor pixels");
  }
  w.u16(image.width, "width");
  w.u16(image.height, "height");
  w.bytes(image.pixels);
};

const encodeInput = (event: InputEvent, w: Writer): void => {
  w.u8(INPUT_KINDS[event.kind], "input kind");
  switch (event.kind) {
    case "pointer_move": {
      w.u16(event.x, "x");
      w.u16(event.y, "y");
      break;
    }
    case "pointer_down":
    case "pointer_up": {
      w.u16(event.x, "x");
      w.u16(event.y, "y");
      w.u8(BUTTONS.indexOf(event.button), "button");
      break;
    }
    case "wheel": {
      w.u16(event.x, "x");
      w.u16(event.y, "y");
      w.i32(event.dx, "dx");
      w.i32(event.dy, "dy");
      w.u8(event.continuous ? 1 : 0, "continuous");
      break;
    }
    case "key_down":
    case "key_up": {
      w.u32(event.keysym, "keysym");
      w.str(event.code, "key code");
      break;
    }
    default: {
      unreachable(event);
    }
  }
};

const encodePayload = (frame: StreamFrame, w: Writer): void => {
  switch (frame.type) {
    case "config": {
      w.viewport(frame.viewport);
      w.str(frame.videoCodec, "videoCodec");
      w.str(frame.audioCodec, "audioCodec");
      w.u8(MODES.indexOf(frame.mode), "mode");
      break;
    }
    case "tile": {
      w.u16(frame.x, "x");
      w.u16(frame.y, "y");
      w.u16(frame.width, "width");
      w.u16(frame.height, "height");
      w.bytes(frame.webp);
      break;
    }
    case "video": {
      w.u64(frame.tsUs, "tsUs");
      w.u8(frame.keyframe ? 1 : 0, "keyframe");
      w.bytes(frame.h264);
      break;
    }
    case "cursor": {
      encodeCursor(frame, w);
      break;
    }
    case "clipboard": {
      w.str(frame.mime, "clipboard mime");
      w.bytes(frame.data);
      break;
    }
    case "audio": {
      w.u64(frame.tsUs, "tsUs");
      w.bytes(frame.opus);
      break;
    }
    case "file_download": {
      w.str(frame.path, "path");
      break;
    }
    case "input": {
      encodeInput(frame.event, w);
      break;
    }
    case "resize": {
      w.viewport(frame.viewport);
      break;
    }
    case "file_drop": {
      checkDropCount(frame.paths.length);
      w.u16(frame.x, "x");
      w.u16(frame.y, "y");
      w.u16(frame.paths.length, "path count");
      for (const path of frame.paths) {
        w.str(path, "path");
      }
      break;
    }
    case "request_keyframe": {
      break;
    }
    case "time_zone": {
      checkTimeZone(frame.name, frame.offsetMinutes);
      w.str(frame.name, "time zone name");
      w.i16(frame.offsetMinutes, "time zone offset");
      break;
    }
    case "watch": {
      w.u8(frame.active ? 1 : 0, "active");
      break;
    }
    case "mode": {
      w.u8(MODES.indexOf(frame.mode), "mode");
      w.str(frame.actorId, "actorId");
      w.u8(frame.reason === undefined ? 0 : 1, "reason presence");
      if (frame.reason !== undefined) {
        w.str(frame.reason, "reason");
      }
      break;
    }
    default: {
      unreachable(frame);
    }
  }
};

/** Encodes a frame, header included. Throws a {@link ProtocolError}. */
export const encodeFrame = (frame: StreamFrame): Uint8Array<ArrayBuffer> => {
  const writer = new Writer();
  encodePayload(frame, writer);
  if (writer.length > MAX_PAYLOAD_LENGTH) {
    throw new ProtocolError(
      "payload_too_large",
      `payload of ${writer.length} bytes exceeds the ${MAX_PAYLOAD_LENGTH}-byte limit`
    );
  }
  return writer.frame(FRAME_TAGS[frame.type]);
};

const decodeCursor = (r: Reader): StreamFrame => {
  const kind = r.oneOf(CURSOR_KINDS, "cursor kind");
  const hotX = r.u16();
  const hotY = r.u16();
  if (kind === "css") {
    const name = r.str("cursor name");
    return { hotX, hotY, image: { kind, name }, type: "cursor" };
  }
  const width = r.u16();
  const height = r.u16();
  const pixels = r.rest();
  if (pixels.length !== rgbaLength(width, height)) {
    throw invalid("cursor pixels");
  }
  return {
    hotX,
    hotY,
    image: { height, kind, pixels, width },
    type: "cursor",
  };
};

const decodeInput = (r: Reader): InputEvent => {
  const kind = KINDS_BY_BYTE.get(r.u8());
  switch (kind) {
    case "pointer_move": {
      const x = r.u16();
      const y = r.u16();
      return { kind, x, y };
    }
    case "pointer_down":
    case "pointer_up": {
      const x = r.u16();
      const y = r.u16();
      const button = r.oneOf(BUTTONS, "button");
      return { button, kind, x, y };
    }
    case "wheel": {
      const x = r.u16();
      const y = r.u16();
      const dx = r.i32();
      const dy = r.i32();
      const continuous = r.bool("wheel continuous");
      return { continuous, dx, dy, kind, x, y };
    }
    case "key_down":
    case "key_up": {
      const keysym = r.u32();
      const code = r.str("key code");
      return { code, keysym, kind };
    }
    case undefined: {
      throw invalid("input kind");
    }
    default: {
      return unreachable(kind);
    }
  }
};

const decodePayload = (type: StreamFrame["type"], r: Reader): StreamFrame => {
  switch (type) {
    case "config": {
      const viewport = r.viewport();
      const videoCodec = r.str("videoCodec");
      const audioCodec = r.str("audioCodec");
      const mode = r.oneOf(MODES, "mode");
      return { audioCodec, mode, type, videoCodec, viewport };
    }
    case "tile": {
      const x = r.u16();
      const y = r.u16();
      const width = r.u16();
      const height = r.u16();
      const webp = r.rest();
      return { height, type, webp, width, x, y };
    }
    case "video": {
      const tsUs = r.u64();
      const keyframe = r.bool("keyframe");
      const h264 = r.rest();
      return { h264, keyframe, tsUs, type };
    }
    case "cursor": {
      return decodeCursor(r);
    }
    case "clipboard": {
      const mime = r.str("clipboard mime");
      const data = r.rest();
      return { data, mime, type };
    }
    case "audio": {
      const tsUs = r.u64();
      const opus = r.rest();
      return { opus, tsUs, type };
    }
    case "file_download": {
      const path = r.str("path");
      return { path, type };
    }
    case "input": {
      const event = decodeInput(r);
      return { event, type };
    }
    case "resize": {
      const viewport = r.viewport();
      return { type, viewport };
    }
    case "file_drop": {
      const x = r.u16();
      const y = r.u16();
      const count = r.u16();
      checkDropCount(count);
      const paths: string[] = [];
      for (let index = 0; index < count; index += 1) {
        paths.push(r.str("path"));
      }
      return { paths, type, x, y };
    }
    case "request_keyframe": {
      return { type };
    }
    case "time_zone": {
      const name = r.str("time zone name");
      const offsetMinutes = r.i16();
      checkTimeZone(name, offsetMinutes);
      return { name, offsetMinutes, type };
    }
    case "watch": {
      const active = r.bool("active");
      return { active, type };
    }
    case "mode": {
      const mode = r.oneOf(MODES, "mode");
      const actorId = r.str("actorId");
      if (!r.bool("reason presence")) {
        return { actorId, mode, type };
      }
      const reason = r.str("reason");
      return { actorId, mode, reason, type };
    }
    default: {
      return unreachable(type);
    }
  }
};

/**
 * Decodes the first frame in `bytes`, returning it and the number of bytes
 * it took, so a byte stream can be read frame by frame. Throws a
 * {@link ProtocolError}; its code is `incomplete` when `bytes` ends before
 * the frame does.
 *
 * Binary payload fields (`webp`, `h264`, `opus`, `pixels`, `data`) are
 * zero-copy views into `bytes`; callers that reuse the backing buffer must
 * copy any payload they retain.
 */
export const decodeFrame = (
  bytes: Uint8Array
): { frame: StreamFrame; length: number } => {
  if (bytes.length < HEADER_LENGTH) {
    throw new ProtocolError(
      "incomplete",
      `incomplete frame: ${HEADER_LENGTH - bytes.length} more bytes needed`
    );
  }
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.length);
  const tag = view.getUint8(0);
  const type = TYPES_BY_TAG.get(tag);
  if (type === undefined) {
    throw new ProtocolError(
      "unknown_tag",
      `unknown frame tag 0x${tag.toString(16).padStart(2, "0")}`
    );
  }
  const length = view.getUint32(1);
  if (length > MAX_PAYLOAD_LENGTH) {
    throw new ProtocolError(
      "payload_too_large",
      `payload of ${length} bytes exceeds the ${MAX_PAYLOAD_LENGTH}-byte limit`
    );
  }
  const end = HEADER_LENGTH + length;
  if (bytes.length < end) {
    throw new ProtocolError(
      "incomplete",
      `incomplete frame: ${end - bytes.length} more bytes needed`
    );
  }
  const reader = new Reader(bytes.subarray(HEADER_LENGTH, end), type);
  const frame = decodePayload(type, reader);
  reader.finish();
  return { frame, length: end };
};
