import {
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from "vite-plus/test";

import { Seat } from "../src/index.ts";
import type { SeatEvent, WindowInfo } from "../src/index.ts";
import { FakeSocket } from "./fake-socket.ts";
import { host, json, seat, seatJson } from "./host.ts";
import type { Sent } from "./host.ts";

const ACTIONS = "http://127.0.0.1:7420/v1/seats/seat_1/actions";

/** A Seat on a stand-in host that answers each request with `answer`. */
const seatOn = async (answer: (sent: Sent) => Response = seatJson) => {
  let created = false;
  const { client, sent } = host((request) => {
    if (created) {
      return answer(request);
    }
    created = true;
    return json(seat, 201);
  });
  const opened = await client.seats.create();
  sent.length = 0;
  return { opened, sent };
};

const window: WindowInfo = {
  appId: "chromium",
  focused: true,
  height: 900,
  id: "w1",
  minimized: false,
  title: "Invoices",
  width: 1440,
  x: 0,
  y: 0,
};

/** The action a request's body runs. */
const actionType = (body: unknown): unknown =>
  typeof body === "object" && body !== null && "type" in body
    ? body.type
    : undefined;

describe(Seat, () => {
  beforeEach(() => {
    FakeSocket.opened.length = 0;
    FakeSocket.refuse = false;
    vi.stubGlobal("WebSocket", FakeSocket);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("sends every input action, guarded by the window that must have focus", async () => {
    const { opened, sent } = await seatOn();
    await opened.click({ clicks: 2, expectedWindowId: "w1", x: 10, y: 20 });
    await opened.click({ button: "right", ref: "e3" });
    await opened.move({ x: 5, y: 6 });
    await opened.drag(
      { x: 1, y: 2 },
      { x: 3, y: 4 },
      { expectedWindowId: "w1" }
    );
    await opened.scroll({ dx: 0, dy: 240, expectedWindowId: "w1", x: 7, y: 8 });
    await opened.type("hello");
    await opened.typeSecret("hunter2", { expectedWindowId: "w1" });
    await opened.key("Ctrl+L", { expectedWindowId: "w1" });
    await opened.wait(500);
    await opened.focusWindow("w2");
    await opened.clipboardSet("copied");
    await opened.requestHuman("Enter the 2FA code");

    expect(
      sent.every(({ method, url }) => method === "POST" && url === ACTIONS)
    ).toBeTruthy();
    expect(sent.map(({ body }) => body)).toStrictEqual([
      { clicks: 2, expectedWindowId: "w1", type: "click", x: 10, y: 20 },
      { button: "right", ref: "e3", type: "click" },
      { type: "move", x: 5, y: 6 },
      {
        expectedWindowId: "w1",
        from: { x: 1, y: 2 },
        to: { x: 3, y: 4 },
        type: "drag",
      },
      { dx: 0, dy: 240, expectedWindowId: "w1", type: "scroll", x: 7, y: 8 },
      { text: "hello", type: "type" },
      { expectedWindowId: "w1", secret: "hunter2", type: "type_secret" },
      { chord: "Ctrl+L", expectedWindowId: "w1", type: "key" },
      { ms: 500, type: "wait" },
      { type: "focus_window", windowId: "w2" },
      { text: "copied", type: "clipboard_set" },
      { reason: "Enter the 2FA code", type: "request_human" },
    ]);
  });

  it("launches a page, the browser alone, or a program with its arguments", async () => {
    const { opened, sent } = await seatOn();
    await opened.launch({ url: "https://app.example.com" });
    await opened.launch();
    await opened.launch({
      args: ["--new-window", "notes.txt"],
      program: "gedit",
    });

    expect(sent.map(({ body }) => body)).toStrictEqual([
      { type: "launch", url: "https://app.example.com" },
      { type: "launch" },
      { args: ["--new-window", "notes.txt"], program: "gedit", type: "launch" },
    ]);
  });

  it("reads windows, the clipboard, a filtered accessibility tree and DevTools results", async () => {
    const tree = {
      nodes: [{ name: "Pay", ref: "e1", role: "button" }],
      windowId: "w1",
    };
    const answers = new Map<unknown, unknown>([
      ["a11y_tree", tree],
      ["cdp", { result: { value: 2 } }],
      ["clipboard_get", { text: "copied" }],
      ["windows", { windows: [window] }],
    ]);
    const { opened, sent } = await seatOn(({ body }) =>
      json(answers.get(actionType(body)))
    );

    const read = [
      await opened.windows(),
      await opened.clipboardGet(),
      await opened.a11yTree({ maxDepth: 4, roles: ["button"], windowId: "w1" }),
      await opened.a11yTree(),
      await opened.cdp("Runtime.evaluate", { expression: "1 + 1" }, "page-1"),
      await opened.cdp("Page.reload"),
    ];

    expect(read).toStrictEqual([
      [window],
      "copied",
      tree,
      tree,
      { value: 2 },
      { value: 2 },
    ]);
    expect(sent.map(({ body }) => body)).toStrictEqual([
      { type: "windows" },
      { type: "clipboard_get" },
      { maxDepth: 4, roles: ["button"], type: "a11y_tree", windowId: "w1" },
      { type: "a11y_tree" },
      {
        method: "Runtime.evaluate",
        params: { expression: "1 + 1" },
        target: "page-1",
        type: "cdp",
      },
      { method: "Page.reload", type: "cdp" },
    ]);
  });

  it("writes and reads files, escaping each path segment", async () => {
    const stored = new Uint8Array([1, 2, 3]);
    const { opened, sent } = await seatOn(({ method }) =>
      method === "PUT"
        ? json({ bytes: 3, path: "reports/q1 #2.csv" })
        : new Response(stored, {
            headers: { "content-type": "application/octet-stream" },
          })
    );

    await expect(
      opened.files.put("reports/q1 #2.csv", "a,b")
    ).resolves.toStrictEqual({
      bytes: 3,
      path: "reports/q1 #2.csv",
    });
    await opened.files.put("raw.bin", stored);
    await expect(opened.files.get("reports/q1 #2.csv")).resolves.toStrictEqual(
      stored
    );

    const [text, raw, read] = sent;
    expect(text).toMatchObject({
      body: new TextEncoder().encode("a,b"),
      headers: { "content-type": "application/octet-stream" },
      method: "PUT",
      url: "http://127.0.0.1:7420/v1/seats/seat_1/files/reports/q1%20%232.csv",
    });
    expect(raw?.body).toStrictEqual(stored);
    expect(read).toMatchObject({
      method: "GET",
      url: "http://127.0.0.1:7420/v1/seats/seat_1/files/reports/q1%20%232.csv",
    });
  });

  it.each([
    "../../seat_2/files/secret.txt",
    "../replay",
    "reports/../../replay",
    ".",
    "..",
    "",
    "/abs",
    "a/",
    "a//b",
    "a/./b",
    "a\\..\\b",
    "a\0b",
    "a\nb",
    "a\u001Fb",
    "a\u007Fb",
    ".bashrc",
    ".ssh/id_ed25519",
    "Documents/.hidden",
  ])("refuses the file path %j, sending nothing", async (path) => {
    const { opened, sent } = await seatOn();
    await expect(opened.files.get(path)).rejects.toThrow(RangeError);
    await expect(opened.files.put(path, "x")).rejects.toThrow(RangeError);
    expect(sent).toStrictEqual([]);
  });

  it("downloads the replay and captures screenshots as bytes", async () => {
    const mp4 = new Uint8Array([0, 0, 0, 0x18, 0x66, 0x74, 0x79, 0x70]);
    const webp = new Uint8Array([0x52, 0x49, 0x46, 0x46]);
    const { opened, sent } = await seatOn(({ method }) =>
      method === "GET"
        ? new Response(mp4, { headers: { "content-type": "video/mp4" } })
        : new Response(webp, { headers: { "content-type": "image/webp" } })
    );

    await expect(opened.replay()).resolves.toStrictEqual(mp4);
    await expect(opened.screenshot()).resolves.toStrictEqual(webp);
    expect(
      sent.map(({ method, url, body }) => [method, url, body])
    ).toStrictEqual([
      ["GET", "http://127.0.0.1:7420/v1/seats/seat_1/replay", undefined],
      ["POST", ACTIONS, { type: "screenshot" }],
    ]);
  });

  it("switches its mode, keeping what the host answered", async () => {
    const human = { ...seat, mode: "human" as const };
    const { opened, sent } = await seatOn(() => json(human));
    await expect(
      opened.setMode("human", { note: "Your turn" })
    ).resolves.toStrictEqual(human);
    expect(opened.info).toStrictEqual(human);
    expect(sent[0]?.body).toStrictEqual({ mode: "human", note: "Your turn" });
  });

  it("names its WebSocket addresses, secure behind https", async () => {
    const { opened } = await seatOn();
    expect(opened.eventsUrl()).toBe(
      "ws://127.0.0.1:7420/v1/seats/seat_1/events"
    );
    expect(opened.cdpUrl()).toBe("ws://127.0.0.1:7420/v1/seats/seat_1/cdp");
    expect(opened.cdpUrl("ABC123")).toBe(
      "ws://127.0.0.1:7420/v1/seats/seat_1/cdp?target=ABC123"
    );

    const { client } = host(() => json(seat), {
      baseUrl: "https://seats.example.com/",
    });
    const secure = await client.seats.get("seat_1");
    expect(secure.eventsUrl()).toBe(
      "wss://seats.example.com/v1/seats/seat_1/events"
    );
  });

  it("listens to events with a fresh observe token until closed", async () => {
    const { opened, sent } = await seatOn(() =>
      json({ expiresAt: 1, streamUrl: "ws://x", token: "tok.sig" }, 201)
    );
    const events: SeatEvent[] = [];
    const closes: [number, string][] = [];
    const subscription = await opened.connectEvents(
      (event) => {
        events.push(event);
      },
      {
        onClose: (code, reason) => {
          closes.push([code, reason]);
        },
      }
    );

    expect(sent[0]).toMatchObject({
      body: { mode: "observe" },
      method: "POST",
      url: "http://127.0.0.1:7420/v1/seats/seat_1/viewer-tokens",
    });
    const [socket] = FakeSocket.opened;
    expect(socket).toMatchObject({
      protocols: ["hotseat.v1", "hotseat.token.tok.sig"],
      url: "ws://127.0.0.1:7420/v1/seats/seat_1/events",
    });

    const changed: SeatEvent = { type: "window_changed", windows: [window] };
    const asked: SeatEvent = {
      reason: "Enter the 2FA code",
      type: "human_requested",
    };
    socket?.receive(JSON.stringify(changed));
    socket?.receive(JSON.stringify(asked));
    expect(events).toStrictEqual([changed, asked]);

    socket?.hangUp(1001, "seat stopped");
    expect(closes).toStrictEqual([[1001, "seat stopped"]]);
    subscription.close();
    expect(socket?.closed).toBeTruthy();
  });

  it("listens with a given token, and fails when the events can't open", async () => {
    const { opened, sent } = await seatOn();
    await opened.connectEvents(() => {}, { token: "given" });
    expect(sent).toStrictEqual([]);
    expect(FakeSocket.opened[0]?.protocols).toStrictEqual([
      "hotseat.v1",
      "hotseat.token.given",
    ]);

    FakeSocket.refuse = true;
    await expect(
      opened.connectEvents(() => {}, { token: "given" })
    ).rejects.toThrow("the Seat's events couldn't be opened");
  });

  it("fails, without reporting a close, when the events close before opening", async () => {
    const { opened } = await seatOn();
    const closes: [number, string][] = [];
    const connecting = opened.connectEvents(() => {}, {
      onClose: (code, reason) => {
        closes.push([code, reason]);
      },
      token: "given",
    });
    FakeSocket.opened[0]?.hangUp(1008, "invalid token");
    await expect(connecting).rejects.toThrow(
      "the Seat's events couldn't be opened"
    );
    expect(closes).toStrictEqual([]);
  });
});
