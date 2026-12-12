import { ProtocolError } from "./protocol-error.ts";
import type { Viewport } from "./types.ts";

const utf8 = new TextDecoder("utf-8", { fatal: true });

/** Reads one frame's payload, refusing anything that isn't well formed. */
export class Reader {
  readonly #bytes: Uint8Array;
  readonly #view: DataView;
  readonly #frame: string;
  #offset = 0;

  /** `frame` names the frame type in error messages. */
  constructor(bytes: Uint8Array, frame: string) {
    this.#bytes = bytes;
    this.#view = new DataView(bytes.buffer, bytes.byteOffset, bytes.length);
    this.#frame = frame;
  }

  u8(): number {
    return this.#view.getUint8(this.#take(1));
  }

  u16(): number {
    return this.#view.getUint16(this.#take(2));
  }

  i16(): number {
    return this.#view.getInt16(this.#take(2));
  }

  u32(): number {
    return this.#view.getUint32(this.#take(4));
  }

  i32(): number {
    return this.#view.getInt32(this.#take(4));
  }

  u64(): bigint {
    return this.#view.getBigUint64(this.#take(8));
  }

  f32(): number {
    return this.#view.getFloat32(this.#take(4));
  }

  bool(field: string): boolean {
    return this.oneOf([false, true], field);
  }

  /** A byte that indexes `values`. */
  oneOf<T>(values: readonly T[], field: string): T {
    const value = values[this.u8()];
    if (value === undefined) {
      throw new ProtocolError("invalid_value", `${field} has an invalid value`);
    }
    return value;
  }

  /** A `u16` byte length, then UTF-8. */
  str(field: string): string {
    const length = this.u16();
    const at = this.#take(length);
    try {
      return utf8.decode(this.#bytes.subarray(at, at + length));
    } catch {
      throw new ProtocolError("invalid_utf8", `${field} is not valid UTF-8`);
    }
  }

  viewport(): Viewport {
    const width = this.u16();
    const height = this.u16();
    const dpr = this.f32();
    if (!Number.isFinite(dpr) || dpr <= 0) {
      throw new ProtocolError("invalid_value", "dpr has an invalid value");
    }
    return { dpr, height, width };
  }

  /**
   * The bytes left, to the end of the payload: a view of the frame's own
   * bytes, not a copy.
   */
  rest(): Uint8Array {
    const rest = this.#bytes.subarray(this.#offset);
    this.#offset = this.#bytes.length;
    return rest;
  }

  /** Refuses bytes after the last field. */
  finish(): void {
    if (this.#offset !== this.#bytes.length) {
      throw new ProtocolError(
        "trailing_bytes",
        `${this.#frame} frame payload has trailing bytes`
      );
    }
  }

  #take(size: number): number {
    const at = this.#offset;
    if (at + size > this.#bytes.length) {
      throw new ProtocolError(
        "truncated",
        `${this.#frame} frame payload is truncated`
      );
    }
    this.#offset += size;
    return at;
  }
}
