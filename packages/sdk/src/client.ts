import { Seat, seatPath } from "./seat.ts";
import { createTransport } from "./transport.ts";
import type { HotseatClientOptions, Transport } from "./transport.ts";
import type {
  CreateSeatOptions,
  Health,
  SeatInfo,
  SeatMode,
  SetModeOptions,
  UpdateSeatOptions,
  ViewerToken,
  ViewerTokenOptions,
} from "./types.ts";

/** The host's Seats, each named by its id. */
export interface Seats {
  /** Starts a Seat, from a warm snapshot where the host has one. */
  create: (options?: CreateSeatOptions) => Promise<Seat>;
  /** Lists the running and paused Seats. */
  list: () => Promise<SeatInfo[]>;
  /** Gets one Seat. */
  get: (id: string) => Promise<Seat>;
  /** Updates a Seat's live settings. */
  update: (id: string, options: UpdateSeatOptions) => Promise<SeatInfo>;
  /** Destroys a Seat and its disk. */
  destroy: (id: string) => Promise<void>;
  /** Hibernates a Seat to disk. */
  pause: (id: string) => Promise<SeatInfo>;
  /** Wakes a paused Seat. */
  resume: (id: string) => Promise<SeatInfo>;
  /** Switches who drives a Seat. */
  setMode: (
    id: string,
    mode: SeatMode,
    options?: SetModeOptions
  ) => Promise<SeatInfo>;
  /** Mints a short-lived token for a viewer of one Seat. */
  createViewerToken: (
    id: string,
    options?: ViewerTokenOptions
  ) => Promise<ViewerToken>;
}

const seats = (transport: Transport): Seats => ({
  create: async (spec = {}) =>
    new Seat(
      transport,
      await transport.json<SeatInfo>("POST", "/v1/seats", spec)
    ),
  createViewerToken: async (id, options = {}) =>
    await transport.json<ViewerToken>(
      "POST",
      `${seatPath(id)}/viewer-tokens`,
      options
    ),
  destroy: async (id) => {
    await transport.request("DELETE", seatPath(id));
  },
  get: async (id) =>
    new Seat(transport, await transport.json<SeatInfo>("GET", seatPath(id))),
  list: async () => await transport.json<SeatInfo[]>("GET", "/v1/seats"),
  pause: async (id) =>
    await transport.json<SeatInfo>("POST", `${seatPath(id)}/pause`),
  resume: async (id) =>
    await transport.json<SeatInfo>("POST", `${seatPath(id)}/resume`),
  setMode: async (id, mode, options = {}) =>
    await transport.json<SeatInfo>("POST", `${seatPath(id)}/mode`, {
      ...options,
      mode,
    }),
  update: async (id, options) =>
    await transport.json<SeatInfo>("PATCH", seatPath(id), options),
});

/** A client for one Hotseat host's Seat API. */
export class HotseatClient {
  readonly #transport: Transport;
  /** The host's Seats. */
  readonly seats: Seats;

  constructor(options: HotseatClientOptions) {
    this.#transport = createTransport(options);
    this.seats = seats(this.#transport);
  }

  /** Whether the host is up, which driver it runs, and how many Seats. */
  async health(): Promise<Health> {
    return await this.#transport.json<Health>("GET", "/v1/health");
  }
}
