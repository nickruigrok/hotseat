import {
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from "vite-plus/test";

import { defineHotseatViewer, HotseatViewerElement } from "../src/element.ts";
import { FakeSocket } from "./fake-socket.ts";

describe("<hotseat-viewer>", () => {
  beforeEach(() => {
    vi.stubGlobal("WebSocket", FakeSocket);
    defineHotseatViewer();
  });

  afterEach(() => {
    document.body.replaceChildren();
    vi.unstubAllGlobals();
    FakeSocket.opened.length = 0;
  });

  it("connects once it has a url and a token, and closes when removed", () => {
    const element = document.createElement("hotseat-viewer");
    expect(element).toBeInstanceOf(HotseatViewerElement);
    element.setAttribute("url", "wss://hotseat.test/v1/seats/seat_1/stream");
    document.body.append(element);
    expect(FakeSocket.opened).toStrictEqual([]);

    element.setAttribute("token", "tok_abc");
    const [socket] = FakeSocket.opened;
    expect(socket?.protocols).toStrictEqual([
      "hotseat.v1",
      "hotseat.token.tok_abc",
    ]);

    element.remove();
    expect(socket?.readyState).toBe(FakeSocket.CLOSED);
  });
});
