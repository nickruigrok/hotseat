import { ProtocolError } from "./protocol-error.ts";
import type { Viewport } from "./types.ts";

const utf8 = new TextEncoder();

const checkInteger = (
  value: number,
  min: number,
  max: number,
  field: string
): void => {
  if (!Number.isInteger(value) || value < min || value > max) {
    throw new ProtocolError("invalid_value", `${field} is out of range`);
  }
};

/** The header before every frame's payload, `[u8 tag][u32 length]`. */
export const HEADER_LENGTH = 5;

/**
 * Writes a frame's fields after room for its header, into one buffer that
 * grows as needed, refusing values outside their wire type.
 */
export class Writer {
  #bytes = new Uint8Array(64);
  #view = new DataView(this.#bytes.buffer);
  #end = HEADER_LENGTH;

  /** The payload's length so far. */
  get length(): number {
    return this.#end - HEADER_LENGTH;
  }

  bytes(value: Uint8Array): void {
    // Taken first: taking may grow the buffer.
    const at = this.#take(value.length);
    this.#bytes.set(value, at);
  }

  u8(value: number, field: string): void {
    checkInteger(value, 0, 0xff, field);
    const at = this.#take(1);
    this.#view.setUint8(at, value);
  }

  u16(value: number, field: string): void {
    checkInteger(value, 0, 0xff_ff, field);
    const at = this.#take(2);
    this.#view.setUint16(at, value);
  }

  u32(value: number, field: string): void {
    checkInteger(value, 0, 0xff_ff_ff_ff, field);
    const at = this.#take(4);
    this.#view.setUint32(at, value);
  }

  i32(value: number, field: string): void {
    checkInteger(value, -0x80_00_00_00, 0x7f_ff_ff_ff, field);
    const at = this.#take(4);
    this.#view.setInt32(at, value);
  }

  i16(value: number, field: string): void {
    checkInteger(value, -0x80_00, 0x7f_ff, field);
    const at = this.#take(2);
    this.#view.setInt16(at, value);
  }

  u64(value: bigint, field: string): void {
    if (value < 0n || value > 0xff_ff_ff_ff_ff_ff_ff_ffn) {
      throw new ProtocolError("invalid_value", `${field} is out of range`);
    }
    const at = this.#take(8);
    this.#view.setBigUint64(at, value);
  }

  f32(value: number): void {
    const at = this.#take(4);
    this.#view.setFloat32(at, value);
  }

  /** A `u16` byte length, then UTF-8. */
  str(value: string, field: string): void {
    const bytes = utf8.encode(value);
    if (bytes.length > 0xff_ff) {
      throw new ProtocolError(
        "field_too_long",
        `${field} is longer than 65535 bytes`
      );
    }
    this.u16(bytes.length, field);
    this.bytes(bytes);
  }

  viewport(viewport: Viewport): void {
    if (!Number.isFinite(viewport.dpr) || viewport.dpr <= 0) {
      throw new ProtocolError("invalid_value", "dpr is out of range");
    }
    this.u16(viewport.width, "width");
    this.u16(viewport.height, "height");
    this.f32(viewport.dpr);
  }

  /**
   * The whole frame, `tag` and the payload's length, then the payload, in a
   * buffer of its own size.
   */
  frame(tag: number): Uint8Array<ArrayBuffer> {
    this.#view.setUint8(0, tag);
    this.#view.setUint32(1, this.length);
    return this.#bytes.slice(0, this.#end);
  }

  /** Room for `size` more bytes at the end; where they go. */
  #take(size: number): number {
    const at = this.#end;
    const needed = at + size;
    if (needed > this.#bytes.length) {
      const grown = new Uint8Array(Math.max(needed, this.#bytes.length * 2));
      grown.set(this.#bytes.subarray(0, at));
      this.#bytes = grown;
      this.#view = new DataView(grown.buffer);
    }
    this.#end = needed;
    return at;
  }
}
