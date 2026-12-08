/** An error the Seat API answered with. */
export class HotseatError extends Error {
  override readonly name = "HotseatError";
  /** The HTTP status. */
  readonly status: number;
  /** The API's error code, such as `seat_in_human_mode`. */
  readonly code: string;

  constructor(status: number, code: string, message: string) {
    super(message);
    this.status = status;
    this.code = code;
  }
}
