import { decodeFrame, encodeFrame } from "@hotseat/viewer";
import type {
  SeatClipboardEvent,
  SeatMode,
  StreamFrame,
} from "@hotseat/viewer";
import { act, StrictMode, useRef } from "react";
import { createRoot } from "react-dom/client";
import type { Root } from "react-dom/client";
import {
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from "vite-plus/test";

import { FakeSocket, lastSocket } from "../../viewer/test/fake-socket.ts";
import { HotseatView, useHotseat } from "../src/index.ts";
import type { HotseatHandle } from "../src/index.ts";

declare global {
  var IS_REACT_ACT_ENVIRONMENT: boolean;
}

const URL = "wss://hotseat.test/v1/seats/seat_1/stream";

const Desktop = ({
  token,
  onModeChange,
}: {
  token: string;
  onModeChange?: ((mode: SeatMode) => void) | undefined;
}) => {
  const ref = useRef<HotseatHandle>(null);
  const { connected, mode, takeOver, handBack } = useHotseat(ref);
  return (
    <>
      <output>{connected ? mode : "connecting"}</output>
      {mode === "human" ? (
        <button
          onClick={() => {
            handBack({ note: "done" });
          }}
          type="button"
        >
          Hand back
        </button>
      ) : (
        <button
          onClick={() => {
            takeOver();
          }}
          type="button"
        >
          Take over
        </button>
      )}
      <HotseatView
        onModeChange={onModeChange}
        ref={ref}
        token={token}
        url={URL}
      />
    </>
  );
};

/** Copies text into the Seat with a button, and hears what it copies. */
const Copier = ({
  onClipboard,
}: {
  onClipboard: (clipboard: SeatClipboardEvent) => void;
}) => {
  const ref = useRef<HotseatHandle>(null);
  const { sendClipboard } = useHotseat(ref);
  return (
    <>
      <button
        onClick={() => {
          sendClipboard("from the page");
        }}
        type="button"
      >
        Paste
      </button>
      <HotseatView
        onClipboard={onClipboard}
        ref={ref}
        token="tok_abc"
        url={URL}
      />
    </>
  );
};

let root: Root;

const render = (token: string, onModeChange?: (mode: SeatMode) => void) => {
  act(() => {
    root.render(<Desktop onModeChange={onModeChange} token={token} />);
  });
};

const hostSends = (socket: FakeSocket, frame: StreamFrame): void => {
  act(() => {
    socket.receive(encodeFrame(frame));
  });
};

const clickButton = (): void => {
  act(() => {
    document.querySelector("button")?.click();
  });
};

const text = (selector: string): string | null | undefined =>
  document.querySelector(selector)?.textContent;

/**
 * The frames the viewer sent, but the time zone and whether it watches,
 * which it says as it connects.
 */
const sentFrames = (socket: FakeSocket): StreamFrame[] =>
  socket.sent
    .map((bytes) => decodeFrame(bytes).frame)
    .filter(({ type }) => type !== "time_zone" && type !== "watch");

/** Renders the desktop and lets the host accept its connection. */
const connectedDesktop = (
  onModeChange?: (mode: SeatMode) => void
): FakeSocket => {
  render("tok_abc", onModeChange);
  const socket = lastSocket();
  act(() => {
    socket.open();
  });
  hostSends(socket, { actorId: "agent", mode: "agent", type: "mode" });
  return socket;
};

describe("<HotseatView> with useHotseat", () => {
  beforeEach(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true;
    vi.stubGlobal("WebSocket", FakeSocket);
    const container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    document.body.replaceChildren();
    vi.unstubAllGlobals();
    FakeSocket.opened.length = 0;
  });

  it("renders a canvas and connects with the token", () => {
    render("tok_abc");
    expect(document.querySelector("canvas")).not.toBeNull();
    expect(text("output")).toBe("connecting");
    expect(lastSocket().protocols).toContain("hotseat.token.tok_abc");
  });

  it("follows the Seat's mode", () => {
    const onModeChange = vi.fn<(mode: SeatMode) => void>();
    const socket = connectedDesktop(onModeChange);
    expect(text("output")).toBe("agent");

    hostSends(socket, { actorId: "user_1", mode: "human", type: "mode" });
    expect(text("button")).toBe("Hand back");
    expect(onModeChange.mock.calls).toStrictEqual([["agent"], ["human"]]);
  });

  it("reports no mode change when it unmounts", () => {
    const onModeChange = vi.fn<(mode: SeatMode) => void>();
    const socket = connectedDesktop(onModeChange);
    hostSends(socket, { actorId: "user_1", mode: "human", type: "mode" });
    act(() => {
      root.unmount();
    });
    root = createRoot(document.createElement("div"));

    expect(socket.readyState).toBe(FakeSocket.CLOSED);
    expect(onModeChange.mock.calls).toStrictEqual([["agent"], ["human"]]);
  });

  it("asks to take over and to hand back", () => {
    const socket = connectedDesktop();
    clickButton();
    hostSends(socket, { actorId: "user_1", mode: "human", type: "mode" });
    clickButton();

    expect(sentFrames(socket)).toStrictEqual([
      { actorId: "", mode: "human", type: "mode" },
      { actorId: "", mode: "agent", reason: "done", type: "mode" },
    ]);
  });

  it("reconnects with a new token and closes on unmount", () => {
    render("first");
    const first = lastSocket();
    render("second");
    const second = lastSocket();
    act(() => {
      root.unmount();
    });
    root = createRoot(document.createElement("div"));

    expect(first.readyState).toBe(FakeSocket.CLOSED);
    expect(second.protocols).toContain("hotseat.token.second");
    expect(second.readyState).toBe(FakeSocket.CLOSED);
  });
});

describe("<HotseatView>", () => {
  beforeEach(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true;
    vi.stubGlobal("WebSocket", FakeSocket);
    const container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    document.body.replaceChildren();
    vi.unstubAllGlobals();
    FakeSocket.opened.length = 0;
  });

  it("connects once under strict mode and forwards input once", () => {
    act(() => {
      root.render(
        <StrictMode>
          <HotseatView token="tok_abc" url={URL} />
        </StrictMode>
      );
    });
    const socket = lastSocket();
    expect(
      FakeSocket.opened.filter(
        ({ readyState }) => readyState !== FakeSocket.CLOSED
      )
    ).toStrictEqual([socket]);
    act(() => {
      socket.open();
    });
    hostSends(socket, {
      audioCodec: "opus",
      mode: "human",
      type: "config",
      videoCodec: "avc1.42E01F",
      viewport: { dpr: 1, height: 600, width: 800 },
    });
    act(() => {
      document
        .querySelector("canvas")
        ?.dispatchEvent(
          new KeyboardEvent("keydown", { code: "KeyA", key: "a" })
        );
    });

    expect(sentFrames(socket)).toStrictEqual([
      {
        event: { code: "KeyA", keysym: 0x61, kind: "key_down" },
        type: "input",
      },
    ]);
  });

  it("shares the clipboard both ways", () => {
    const onClipboard = vi.fn<(clipboard: SeatClipboardEvent) => void>();
    act(() => {
      root.render(<Copier onClipboard={onClipboard} />);
    });
    const socket = lastSocket();
    act(() => {
      socket.open();
    });
    hostSends(socket, {
      data: new TextEncoder().encode("from the Seat"),
      mime: "text/plain;charset=utf-8",
      type: "clipboard",
    });
    clickButton();

    expect(onClipboard.mock.calls.map(([event]) => event.text)).toStrictEqual([
      "from the Seat",
    ]);
    expect(sentFrames(socket)).toStrictEqual([
      {
        data: new TextEncoder().encode("from the page"),
        mime: "text/plain;charset=utf-8",
        type: "clipboard",
      },
    ]);
  });
});
