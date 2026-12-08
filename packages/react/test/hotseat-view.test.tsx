import { decodeFrame, encodeFrame } from "@hotseat/viewer";
import type { SeatMode, StreamFrame } from "@hotseat/viewer";
import { act, useRef } from "react";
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

const sentFrames = (socket: FakeSocket): StreamFrame[] =>
  socket.sent.map((bytes) => decodeFrame(bytes).frame);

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
