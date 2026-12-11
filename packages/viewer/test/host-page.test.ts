import {
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from "vite-plus/test";

import { encodeFrame } from "../src/frames.ts";
import { FakeAudioContext } from "./fake-audio-context.ts";
import { resetMedia, stubMedia } from "./fake-media.ts";
import { FakeResizeObserver } from "./fake-resize-observer.ts";
import { FakeSocket, lastSocket } from "./fake-socket.ts";
import { config, sentFrames } from "./seat.ts";

/** The host's viewer page, its script aside. */
const PAGE = `
  <span id="status-id"></span>
  <span id="mode-pill" data-state="observe"><span id="status">Connecting…</span></span>
  <button id="drive" type="button" hidden>Take seat</button>
  <button id="reconnect" type="button" hidden>Reconnect</button>
  <button id="audio" type="button"></button>
  <button id="fullscreen" type="button"></button>
  <main id="stage"><canvas id="screen" tabindex="0"></canvas></main>
`;

/** A viewer token of `mode`, its signature aside. */
const token = (mode: string): string =>
  `${btoa(JSON.stringify({ mode })).replaceAll("=", "").replaceAll("+", "-").replaceAll("/", "_")}.signature`;

/** The page's element `id`. */
const element = (id: string): HTMLElement => {
  const found = document.querySelector(`#${id}`);
  if (!(found instanceof HTMLElement)) {
    throw new TypeError(`the page has no #${id}`);
  }
  return found;
};

const text = (id: string): string | null => element(id).textContent;

const hidden = (id: string): boolean => element(id).hidden === true;

const click = (id: string): void => {
  element(id).click();
};

/** What the sound button says: muted, its label and its title. */
const sound = (): (string | null | undefined)[] => {
  const button = element("audio");
  return [
    button.dataset.muted,
    button.getAttribute("aria-label"),
    button.title,
  ];
};

/** Opens the page at `fragment`, as `hotseat open` does. */
const open = async (fragment: string): Promise<void> => {
  history.replaceState(null, "", `/seats/seat%201${fragment}`);
  vi.resetModules();
  await import("../src/host-page.ts");
};

/** The browser lays the stage out at a new size. */
const layout = (width: number, height: number): void => {
  for (const observer of FakeResizeObserver.made) {
    observer.resize(width, height);
  }
};

describe("the host's viewer page", () => {
  beforeEach(() => {
    vi.stubGlobal("WebSocket", FakeSocket);
    vi.stubGlobal("ResizeObserver", FakeResizeObserver);
    document.body.innerHTML = PAGE;
  });

  afterEach(() => {
    vi.unstubAllGlobals();
    FakeSocket.opened.length = 0;
    FakeResizeObserver.made.length = 0;
  });

  it("refuses a link without a valid token, and opens nothing", async () => {
    await open("#token=not%20a%20token");

    expect(text("status")).toBe("This link has no valid viewer token.");
    expect(element("mode-pill").dataset.state).toBe("off");
    expect(FakeSocket.opened).toHaveLength(0);
  });

  it("streams the Seat its path names, with its token kept out of history", async () => {
    await open(`#token=${token("human")}`);

    expect(location.hash).toBe("");
    expect(text("status-id")).toBe("seat 1");
    const socket = lastSocket();
    expect(socket.url).toBe(`ws://${location.host}/v1/seats/seat%201/stream`);
    expect(socket.protocols).toContain(`hotseat.token.${token("human")}`);
    expect(text("status")).toBe("Connecting…");
  });

  it("offers the seat to a driver, and hands it back", async () => {
    await open(`#token=${token("human")}`);
    const socket = lastSocket();
    socket.open();
    socket.receive(encodeFrame(config("agent")));
    expect(text("status")).toBe("Agent");
    expect([hidden("drive"), text("drive")]).toStrictEqual([
      false,
      "Take seat",
    ]);

    click("drive");
    socket.receive(
      encodeFrame({ actorId: "you", mode: "human", type: "mode" })
    );
    expect(text("status")).toBe("You drive");
    expect(text("drive")).toBe("Hand back");
    click("drive");

    expect(
      sentFrames(socket).flatMap((frame) =>
        frame.type === "mode" ? [frame.mode] : []
      )
    ).toStrictEqual(["human", "agent"]);
  });

  it("only shows a watcher what the Seat does", async () => {
    await open(`#token=${token("observe")}`);
    const socket = lastSocket();
    socket.open();
    socket.receive(encodeFrame(config("agent")));

    expect(text("status")).toBe("Agent");
    expect(hidden("drive")).toBeTruthy();
  });

  it("says why the host closed the stream, and reconnects", async () => {
    await open(`#token=${token("human")}`);
    const first = lastSocket();
    first.open();
    first.close(4000, "token expired");
    expect(text("status")).toBe("Token expired");
    expect([hidden("reconnect"), hidden("drive")]).toStrictEqual([false, true]);

    click("reconnect");
    expect(lastSocket()).not.toBe(first);
    expect([text("status"), hidden("reconnect")]).toStrictEqual([
      "Connecting…",
      true,
    ]);
    lastSocket().close();
    expect(text("status")).toBe("Disconnected");
  });

  it("plays the Seat's sound from the host's worklet once the person touches the screen", async () => {
    stubMedia();
    try {
      await open(`#token=${token("human")}`);
      const socket = lastSocket();
      socket.open();
      socket.receive(encodeFrame(config("agent")));
      expect(sound()).toStrictEqual(["true", "Unmute", "Unmute"]);

      element("screen").dispatchEvent(new PointerEvent("pointerdown"));
      expect(sound()).toStrictEqual(["false", "Mute", "Mute"]);
      await vi.waitFor(() => {
        expect(FakeAudioContext.made[0]?.modules).toStrictEqual([
          "/viewer/audio-worklet.js",
        ]);
      });
    } finally {
      resetMedia();
    }
  });

  it("keeps the sound off once the person mutes it, however they interact", async () => {
    stubMedia();
    try {
      await open(`#token=${token("human")}`);
      const socket = lastSocket();
      socket.open();
      socket.receive(encodeFrame(config("agent")));
      element("screen").dispatchEvent(new PointerEvent("pointerdown"));
      click("audio");
      expect(document.activeElement).toBe(element("screen"));
      element("screen").dispatchEvent(new PointerEvent("pointerdown"));
      click("drive");
      expect(sound()).toStrictEqual(["true", "Unmute", "Unmute"]);

      click("audio");
      expect(sound()).toStrictEqual(["false", "Mute", "Mute"]);
    } finally {
      resetMedia();
    }
  });

  it("starts the sound when the person takes the seat", async () => {
    stubMedia();
    try {
      await open(`#token=${token("human")}`);
      const socket = lastSocket();
      socket.open();
      socket.receive(encodeFrame(config("agent")));
      click("drive");

      expect(element("audio").dataset.muted).toBe("false");
    } finally {
      resetMedia();
    }
  });

  it("lays the screen out whole in the stage, and has the Seat follow it", async () => {
    vi.useFakeTimers();
    vi.stubGlobal("devicePixelRatio", 2);
    try {
      await open(`#token=${token("human")}`);
      const socket = lastSocket();
      socket.open();
      socket.receive(
        encodeFrame(config("human", { dpr: 2, height: 800, width: 1280 }))
      );
      const { style } = element("screen");
      const size = (): string[] => [style.width, style.height];

      layout(1000.6, 700.4);
      expect(size()).toStrictEqual(["1000px", "625px"]);
      vi.advanceTimersByTime(150);
      expect(
        sentFrames(socket).flatMap((frame) =>
          frame.type === "resize" ? [frame.viewport] : []
        )
      ).toStrictEqual([{ dpr: 2, height: 700, width: 1000 }]);
      socket.receive(
        encodeFrame(config("human", { dpr: 2, height: 700, width: 1000 }))
      );
      expect(size()).toStrictEqual(["1000px", "700px"]);
    } finally {
      vi.useRealTimers();
    }
  });
});
