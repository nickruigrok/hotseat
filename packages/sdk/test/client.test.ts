import { describe, expect, it } from "vite-plus/test";

import { HotseatClient, HotseatError } from "../src/index.ts";
import type { A11yTree, SeatInfo } from "../src/index.ts";
import { host, json, seat, seatJson } from "./host.ts";

describe(HotseatClient, () => {
  it("creates a Seat with a custom light/dark theme and an API key", async () => {
    const { client, sent } = host(() => json(seat, 201));
    const created = await client.seats.create({
      theme: {
        accent: "#635BFF",
        chrome: "windowed",
        dark: { accent: "#818CF8", surface: "#131929", wallpaper: "dunes" },
        light: {
          surface: "#FFFFFF",
          wallpaper: "data:image/webp;base64,UklGRg==",
        },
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
              wallpaper: "dunes",
            },
            light: {
              surface: "#FFFFFF",
              wallpaper: "data:image/webp;base64,UklGRg==",
            },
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

  it("creates a Seat with open egress and narrows it live", async () => {
    const { client, sent } = host(({ method }) =>
      json(seat, method === "POST" ? 201 : 200)
    );
    const created = await client.seats.create({ egress: { policy: "allow" } });
    await created.update({
      egress: { hosts: ["github.com", "*.openai.com"], policy: "allowlist" },
    });
    await created.update({ egress: { policy: "allow" } });

    expect(
      sent.map(({ method, url, body }) => [method, url, body])
    ).toStrictEqual([
      [
        "POST",
        "http://127.0.0.1:7420/v1/seats",
        { egress: { policy: "allow" } },
      ],
      [
        "PATCH",
        "http://127.0.0.1:7420/v1/seats/seat_1",
        {
          egress: {
            hosts: ["github.com", "*.openai.com"],
            policy: "allowlist",
          },
        },
      ],
      [
        "PATCH",
        "http://127.0.0.1:7420/v1/seats/seat_1",
        { egress: { policy: "allow" } },
      ],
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

  it("reads the host's health", async () => {
    const health = { driver: "libkrun", seats: 2, status: "ok" };
    const { client, sent } = host(() => json(health));
    await expect(client.health()).resolves.toStrictEqual(health);
    expect(sent[0]).toMatchObject({
      method: "GET",
      url: "http://127.0.0.1:7420/v1/health",
    });
  });

  it("manages a Seat by its id alone", async () => {
    const token = {
      expiresAt: 1_800_000_000,
      streamUrl: "ws://127.0.0.1:7420/v1/seats/seat_1/stream",
      token: "tok_abc",
    };
    const { client, sent } = host(({ url }) =>
      url.endsWith("/viewer-tokens") ? json(token, 201) : json(seat)
    );
    const answered = [
      await client.seats.update("seat_1", { egress: { policy: "deny" } }),
      await client.seats.pause("seat_1"),
      await client.seats.resume("seat_1"),
      await client.seats.setMode("seat_1", "agent", {
        actorId: "ops@example.com",
        note: "Signed in",
      }),
      await client.seats.createViewerToken("seat_1", { mode: "human" }),
    ];
    expect(answered).toStrictEqual([seat, seat, seat, seat, token]);
    await client.seats.destroy("seat_1");

    expect(
      sent.map(({ method, url, body }) => [method, url, body])
    ).toStrictEqual([
      [
        "PATCH",
        "http://127.0.0.1:7420/v1/seats/seat_1",
        { egress: { policy: "deny" } },
      ],
      ["POST", "http://127.0.0.1:7420/v1/seats/seat_1/pause", undefined],
      ["POST", "http://127.0.0.1:7420/v1/seats/seat_1/resume", undefined],
      [
        "POST",
        "http://127.0.0.1:7420/v1/seats/seat_1/mode",
        { actorId: "ops@example.com", mode: "agent", note: "Signed in" },
      ],
      [
        "POST",
        "http://127.0.0.1:7420/v1/seats/seat_1/viewer-tokens",
        { mode: "human" },
      ],
      ["DELETE", "http://127.0.0.1:7420/v1/seats/seat_1", undefined],
    ]);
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
