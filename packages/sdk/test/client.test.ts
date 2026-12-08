import { describe, expect, it } from "vite-plus/test";

import { HotseatClient, HotseatError } from "../src/index.ts";
import type { A11yTree, SeatInfo } from "../src/index.ts";

interface Sent {
  method: string;
  url: string;
  headers: Record<string, string>;
  body: unknown;
}

const seat: SeatInfo = {
  id: "seat_1",
  mode: "agent",
  spec: {
    audio: false,
    egress: { policy: "deny" },
    image: "hotseat/default",
    record: false,
    resources: { memoryMb: 1024, vcpus: 2 },
    theme: "light",
    viewport: { dpr: 1, height: 900, width: 1440 },
  },
  status: "running",
};

/** A host that answers every request with `answer`, recording each request. */
const seatJson = (): Response => json(seat);

const host = (answer: () => Response) => {
  const sent: Sent[] = [];
  const fetchStub: typeof fetch = async (input, init) => {
    const headers = new Headers(init?.headers);
    sent.push({
      body: typeof init?.body === "string" ? JSON.parse(init.body) : undefined,
      headers: Object.fromEntries(headers),
      method: init?.method ?? "GET",
      url: input instanceof Request ? input.url : input.toString(),
    });
    return await Promise.resolve(answer());
  };
  const client = new HotseatClient({
    apiKey: "hs_test",
    baseUrl: "http://127.0.0.1:7420/",
    fetch: fetchStub,
  });
  return { client, sent };
};

const json = (body: unknown, status = 200): Response =>
  Response.json(body, { status });

describe(HotseatClient, () => {
  it("creates a Seat with a custom light/dark theme and an API key", async () => {
    const { client, sent } = host(() => json(seat, 201));
    const created = await client.seats.create({
      theme: {
        accent: "#635BFF",
        chrome: "windowed",
        dark: { accent: "#818CF8", surface: "#131929", wallpaper: "#0B1020" },
        light: { surface: "#FFFFFF", wallpaper: "#F6F9FC" },
        mode: "light",
        radius: 8,
      },
      viewport: { height: 900, width: 1440 },
    });

    expect(created.id).toBe("seat_1");
    expect(created.info).toStrictEqual(seat);
    expect(sent).toStrictEqual([
      {
        body: {
          theme: {
            accent: "#635BFF",
            chrome: "windowed",
            dark: {
              accent: "#818CF8",
              surface: "#131929",
              wallpaper: "#0B1020",
            },
            light: { surface: "#FFFFFF", wallpaper: "#F6F9FC" },
            mode: "light",
            radius: 8,
          },
          viewport: { height: 900, width: 1440 },
        },
        headers: {
          authorization: "Bearer hs_test",
          "content-type": "application/json",
        },
        method: "POST",
        url: "http://127.0.0.1:7420/v1/seats",
      },
    ]);
  });

  it("lists and gets Seats", async () => {
    const { client, sent } = host(() => json([seat]));
    await expect(client.seats.list()).resolves.toStrictEqual([seat]);
    expect(sent[0]).toMatchObject({
      method: "GET",
      url: "http://127.0.0.1:7420/v1/seats",
    });
  });

  it("escapes ids in paths", async () => {
    const { client, sent } = host(() => json(seat));
    await client.seats.get("a/../b");
    expect(sent[0]?.url).toBe("http://127.0.0.1:7420/v1/seats/a%2F..%2Fb");
  });

  it("runs launch, ref click, pixel click, type, key and drag actions", async () => {
    const { client, sent } = host(() => json(seat));
    const created = await client.seats.create();
    await created.launch({ url: "https://app.example.com" });
    await created.click({ ref: "e14" });
    await created.click({ x: 420, y: 180 });
    await created.type("INV-2026-0042");
    await created.key("Enter");
    await created.act({
      from: { x: 1, y: 2 },
      to: { x: 3, y: 4 },
      type: "drag",
    });

    expect(
      sent.slice(1).map(({ method, url, body }) => ({ body, method, url }))
    ).toStrictEqual([
      {
        body: { type: "launch", url: "https://app.example.com" },
        method: "POST",
        url: "http://127.0.0.1:7420/v1/seats/seat_1/actions",
      },
      {
        body: { ref: "e14", type: "click" },
        method: "POST",
        url: "http://127.0.0.1:7420/v1/seats/seat_1/actions",
      },
      {
        body: { type: "click", x: 420, y: 180 },
        method: "POST",
        url: "http://127.0.0.1:7420/v1/seats/seat_1/actions",
      },
      {
        body: { text: "INV-2026-0042", type: "type" },
        method: "POST",
        url: "http://127.0.0.1:7420/v1/seats/seat_1/actions",
      },
      {
        body: { chord: "Enter", type: "key" },
        method: "POST",
        url: "http://127.0.0.1:7420/v1/seats/seat_1/actions",
      },
      {
        body: { from: { x: 1, y: 2 }, to: { x: 3, y: 4 }, type: "drag" },
        method: "POST",
        url: "http://127.0.0.1:7420/v1/seats/seat_1/actions",
      },
    ]);
  });

  it("reads the accessibility tree and updates live settings", async () => {
    const tree: A11yTree = {
      nodes: [{ name: "Submit", ref: "e14", role: "button" }],
      windowId: "w1",
    };
    const updated: SeatInfo = {
      ...seat,
      spec: { ...seat.spec, theme: "dark" },
    };
    let answer: () => Response = seatJson;
    const { client, sent } = host(() => answer());
    const created = await client.seats.create();

    answer = () => json(tree);
    await expect(created.a11yTree()).resolves.toStrictEqual(tree);

    answer = () => json(updated);
    await expect(created.update({ theme: "dark" })).resolves.toStrictEqual(
      updated
    );
    expect(sent[2]).toMatchObject({
      body: { theme: "dark" },
      method: "PATCH",
      url: "http://127.0.0.1:7420/v1/seats/seat_1",
    });
  });

  it("returns screenshots as bytes", async () => {
    const png = new Uint8Array([0x89, 0x50, 0x4e, 0x47]);
    let answer: () => Response = seatJson;
    const { client } = host(() => answer());
    const created = await client.seats.create();
    answer = () =>
      new Response(png, { headers: { "content-type": "image/png" } });
    await expect(created.screenshot()).resolves.toStrictEqual(png);
  });

  it("manages the Seat's lifecycle, mode and human handoff", async () => {
    const { client, sent } = host(() => json(seat));
    const created = await client.seats.create();
    await created.requestHuman("Enter 2FA code");
    await created.setMode("human");
    await created.pause();
    await created.resume();
    await created.destroy();

    expect(
      sent.slice(1).map(({ method, url, body }) => [method, url, body])
    ).toStrictEqual([
      [
        "POST",
        "http://127.0.0.1:7420/v1/seats/seat_1/actions",
        { reason: "Enter 2FA code", type: "request_human" },
      ],
      ["POST", "http://127.0.0.1:7420/v1/seats/seat_1/mode", { mode: "human" }],
      ["POST", "http://127.0.0.1:7420/v1/seats/seat_1/pause", undefined],
      ["POST", "http://127.0.0.1:7420/v1/seats/seat_1/resume", undefined],
      ["DELETE", "http://127.0.0.1:7420/v1/seats/seat_1", undefined],
    ]);
  });

  it("mints viewer tokens", async () => {
    const token = {
      expiresAt: 1_800_000_000,
      streamUrl: "ws://127.0.0.1:7420/v1/seats/seat_1/stream",
      token: "tok_abc",
    };
    let answer: () => Response = seatJson;
    const { client, sent } = host(() => answer());
    const created = await client.seats.create();
    answer = () => json(token);

    await expect(
      created.createViewerToken({ ttlSeconds: 300 })
    ).resolves.toStrictEqual(token);
    expect(sent[1]).toMatchObject({
      body: { ttlSeconds: 300 },
      method: "POST",
      url: "http://127.0.0.1:7420/v1/seats/seat_1/viewer-tokens",
    });
  });

  it("throws the API's error code, such as a Seat in human mode", async () => {
    let answer: () => Response = seatJson;
    const { client } = host(() => answer());
    const created = await client.seats.create();
    answer = () =>
      json(
        {
          error: {
            code: "seat_in_human_mode",
            message: "A person drives this seat.",
          },
        },
        409
      );

    const failure = created.click({ x: 1, y: 1 });
    await expect(failure).rejects.toBeInstanceOf(HotseatError);
    await expect(failure).rejects.toMatchObject({
      code: "seat_in_human_mode",
      message: "A person drives this seat.",
      status: 409,
    });
  });

  it("names the status when the error isn't the API's", async () => {
    const { client } = host(
      () =>
        new Response("<h1>Bad gateway</h1>", {
          status: 502,
          statusText: "Bad Gateway",
        })
    );
    await expect(client.seats.list()).rejects.toMatchObject({
      code: "http_error",
      message: "502 Bad Gateway",
      status: 502,
    });
  });

  it("sends no authorization without an API key", async () => {
    const sent: Headers[] = [];
    const client = new HotseatClient({
      baseUrl: "http://127.0.0.1:7420",
      fetch: async (_input, init) => {
        sent.push(new Headers(init?.headers));
        return await Promise.resolve(json([]));
      },
    });
    await client.seats.list();
    expect(sent[0]?.has("authorization")).toBeFalsy();
  });
});
