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

/** Writes a frame's fields, refusing values outside their wire type. */
export class Writer {
  readonly #chunks: Uint8Array[] = [];
  #length = 0;

  get length(): number {
    return this.#length;
  }

  bytes(value: Uint8Array): void {
    this.#chunks.push(value);
    this.#length += value.length;
  }

  u8(value: number, field: string): void {
    checkInteger(value, 0, 0xff, field);
    this.#number(1, (view) => {
      view.setUint8(0, value);
    });
  }

  u16(value: number, field: string): void {
    checkInteger(value, 0, 0xff_ff, field);
    this.#number(2, (view) => {
      view.setUint16(0, value);
    });
  }

  u32(value: number, field: string): void {
    checkInteger(value, 0, 0xff_ff_ff_ff, field);
    this.#number(4, (view) => {
      view.setUint32(0, value);
    });
  }

  i32(value: number, field: string): void {
    checkInteger(value, -0x80_00_00_00, 0x7f_ff_ff_ff, field);
    this.#number(4, (view) => {
      view.setInt32(0, value);
    });
  }

  u64(value: bigint, field: string): void {
    if (value < 0n || value > 0xff_ff_ff_ff_ff_ff_ff_ffn) {
      throw new ProtocolError("invalid_value", `${field} is out of range`);
    }
    this.#number(8, (view) => {
      view.setBigUint64(0, value);
    });
  }

  f32(value: number): void {
    this.#number(4, (view) => {
      view.setFloat32(0, value);
    });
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

  /** Everything written, as one buffer. */
  toBytes(): Uint8Array<ArrayBuffer> {
    const out = new Uint8Array(this.#length);
    let offset = 0;
    for (const chunk of this.#chunks) {
      out.set(chunk, offset);
      offset += chunk.length;
    }
    return out;
  }

  #number(size: number, write: (view: DataView) => void): void {
    const chunk = new Uint8Array(size);
    write(new DataView(chunk.buffer));
    this.bytes(chunk);
  }
}
