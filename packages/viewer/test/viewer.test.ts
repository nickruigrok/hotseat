import {
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from "vite-plus/test";

import { decodeFrame, encodeFrame } from "../src/frames.ts";
import { HotseatViewer, INITIAL_VIEWER_STATE } from "../src/viewer.ts";
import { FakeSocket, lastSocket } from "./fake-socket.ts";

const URL = "wss://hotseat.test/v1/seats/seat_1/stream";

const connected = (): {
  viewer: HotseatViewer;
  canvas: HTMLCanvasElement;
  socket: FakeSocket;
} => {
  const viewer = new HotseatViewer();
  const canvas = document.createElement("canvas");
  viewer.connect({ canvas, token: "tok_abc", url: URL });
  const socket = lastSocket();
  socket.open();
  return { canvas, socket, viewer };
};

describe(HotseatViewer, () => {
  beforeEach(() => {
    vi.stubGlobal("WebSocket", FakeSocket);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
    FakeSocket.opened.length = 0;
  });

  it("connects with the stream protocol and the token as a subprotocol", () => {
    const { viewer, socket } = connected();
    expect(socket.url).toBe(URL);
    expect(socket.protocols).toStrictEqual([
      "hotseat.v1",
      "hotseat.token.tok_abc",
    ]);
    expect(socket.binaryType).toBe("arraybuffer");
    expect(viewer.state.connected).toBeTruthy();
  });

  it("sizes the canvas and takes the mode from the config frame", () => {
    const { viewer, canvas, socket } = connected();
    const changes = vi.fn<(event: Event) => void>();
    viewer.addEventListener("change", changes);

    socket.receive(
      encodeFrame({
        audioCodec: "opus",
        mode: "agent",
        type: "config",
        videoCodec: "avc1.42E01F",
        viewport: { dpr: 2, height: 800, width: 1280 },
      })
    );

    expect([canvas.width, canvas.height]).toStrictEqual([2560, 1600]);
    expect(viewer.state).toMatchObject({
      mode: "agent",
      viewport: { dpr: 2, height: 800, width: 1280 },
    });
    expect(changes).toHaveBeenCalledOnce();
  });

  it("follows the host's mode confirmations", () => {
    const { viewer, socket } = connected();
    socket.receive(
      encodeFrame({ actorId: "user_1", mode: "human", type: "mode" })
    );
    expect(viewer.state.mode).toBe("human");
  });

  it("applies the host's CSS cursor to the canvas", () => {
    const { canvas, socket } = connected();
    socket.receive(
      encodeFrame({
        hotX: 0,
        hotY: 0,
        image: { kind: "css", name: "text" },
        type: "cursor",
      })
    );
    expect(canvas.style.cursor).toBe("text");
  });

  it("asks for takeover and hand back with mode frames", () => {
    const { viewer, socket } = connected();
    viewer.takeOver();
    viewer.handBack({ note: "MFA completed" });

    expect(socket.sent.map((frame) => decodeFrame(frame).frame)).toStrictEqual([
      { actorId: "", mode: "human", type: "mode" },
      { actorId: "", mode: "agent", reason: "MFA completed", type: "mode" },
    ]);
    expect(viewer.state.mode).toBe(INITIAL_VIEWER_STATE.mode);
  });

  it("sends nothing before the socket opens", () => {
    const viewer = new HotseatViewer();
    viewer.connect({
      canvas: document.createElement("canvas"),
      token: "t",
      url: URL,
    });
    viewer.takeOver();
    expect(lastSocket().sent).toStrictEqual([]);
  });

  it("skips frames it can't read", () => {
    const { viewer, socket } = connected();
    const before = viewer.state;
    socket.receive(new Uint8Array([0x7f, 0, 0, 0, 0]));
    socket.receive(new Uint8Array([0x20, 0, 0, 0, 1, 9]));
    expect(viewer.state).toBe(before);
  });

  it("closes the socket and reports it disconnected", () => {
    const { viewer, socket } = connected();
    viewer.close();
    expect(socket.readyState).toBe(FakeSocket.CLOSED);
    expect(viewer.state.connected).toBeFalsy();
  });

  it("replaces an earlier connection and resets seat state", () => {
    const { viewer, socket: first } = connected();
    first.receive(
      encodeFrame({
        audioCodec: "opus",
        mode: "human",
        type: "config",
        videoCodec: "avc1.42E01F",
        viewport: { dpr: 2, height: 800, width: 1280 },
      })
    );

    viewer.connect({
      canvas: document.createElement("canvas"),
      token: "next",
      url: URL,
    });
    expect(first.readyState).toBe(FakeSocket.CLOSED);
    expect(lastSocket().protocols).toContain("hotseat.token.next");
    expect(viewer.state).toMatchObject({
      connected: false,
      mode: INITIAL_VIEWER_STATE.mode,
      viewport: null,
    });
  });

  it("ignores late events from a superseded socket", () => {
    const { viewer, socket: first } = connected();
    viewer.connect({
      canvas: document.createElement("canvas"),
      token: "next",
      url: URL,
    });

    first.open();
    first.receive(encodeFrame({ actorId: "old", mode: "human", type: "mode" }));
    expect(viewer.state).toMatchObject({
      connected: false,
      mode: INITIAL_VIEWER_STATE.mode,
    });
  });
});
