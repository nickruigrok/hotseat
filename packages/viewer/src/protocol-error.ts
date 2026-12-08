/** Why a frame could not be encoded or decoded. */
export type ProtocolErrorCode =
  | "incomplete"
  | "unknown_tag"
  | "payload_too_large"
  | "truncated"
  | "trailing_bytes"
  | "invalid_utf8"
  | "invalid_value"
  | "field_too_long";

/** A frame that could not be encoded or decoded. */
export class ProtocolError extends Error {
  override readonly name = "ProtocolError";
  readonly code: ProtocolErrorCode;

  constructor(code: ProtocolErrorCode, message: string) {
    super(message);
    this.code = code;
  }
}
