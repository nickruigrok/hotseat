import { HotseatClient } from "../src/index.ts";
import type { HotseatClientOptions, SeatInfo } from "../src/index.ts";

/** One request the stand-in host received. */
export interface Sent {
  method: string;
  url: string;
  headers: Record<string, string>;
  /** A JSON body parsed, bytes as sent, or nothing. */
  body: unknown;
}

export const seat: SeatInfo = {
  id: "seat_1",
  mode: "agent",
  spec: {
    audio: false,
    egress: { policy: "deny" },
    image: "hotseat/default",
    record: false,
    resources: { diskMb: 16_384, memoryMb: 1024, vcpus: 2 },
    theme: "light",
    viewport: { dpr: 1, height: 900, width: 1440 },
  },
  status: "running",
};

export const json = (body: unknown, status = 200): Response =>
  Response.json(body, { status });

export const seatJson = (): Response => json(seat);

/**
 * A client of a stand-in host that answers every request with `answer`,
 * recording each request.
 */
export const host = (
  answer: (sent: Sent) => Response,
  options: Partial<HotseatClientOptions> = {}
) => {
  const sent: Sent[] = [];
  const fetchStub: typeof fetch = async (input, init) => {
    const headers = new Headers(init?.headers);
    const request: Sent = {
      body: typeof init?.body === "string" ? JSON.parse(init.body) : init?.body,
      headers: Object.fromEntries(headers),
      method: init?.method ?? "GET",
      url: input instanceof Request ? input.url : input.toString(),
    };
    sent.push(request);
    return await Promise.resolve(answer(request));
  };
  const client = new HotseatClient({
    apiKey: "hs_test",
    baseUrl: "http://127.0.0.1:7420/",
    fetch: fetchStub,
    ...options,
  });
  return { client, sent };
};
