import { Seat } from "./seat.ts";
import { createTransport } from "./transport.ts";
import type { HotseatClientOptions } from "./transport.ts";
import type { CreateSeatOptions, SeatInfo } from "./types.ts";

/** A client for one Hotseat host's Seat API. */
export class HotseatClient {
  /** The host's Seats. */
  readonly seats: {
    /** Starts a Seat, from a warm snapshot where the host has one. */
    create: (options?: CreateSeatOptions) => Promise<Seat>;
    /** Lists the running and paused Seats. */
    list: () => Promise<SeatInfo[]>;
    /** Gets one Seat. */
    get: (id: string) => Promise<Seat>;
  };

  constructor(options: HotseatClientOptions) {
    const transport = createTransport(options);
    this.seats = {
      create: async (spec = {}) =>
        new Seat(
          transport,
          await transport.json<SeatInfo>("POST", "/v1/seats", spec)
        ),
      get: async (id) =>
        new Seat(
          transport,
          await transport.json<SeatInfo>(
            "GET",
            `/v1/seats/${encodeURIComponent(id)}`
          )
        ),
      list: async () => await transport.json<SeatInfo[]>("GET", "/v1/seats"),
    };
  }
}
