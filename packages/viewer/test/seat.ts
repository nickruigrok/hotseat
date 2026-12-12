import { decodeFrame, encodeFrame } from "../src/frames.ts";
import type { SeatMode, StreamFrame, Viewport } from "../src/types.ts";
import { HotseatViewer } from "../src/viewer.ts";
import { lastSocket } from "./fake-socket.ts";
import type { FakeSocket } from "./fake-socket.ts";

export const STREAM_URL = "wss://hotseat.test/v1/seats/seat_1/stream";

/** The Seat's screen unless a test says otherwise. */
export const SEAT_VIEWPORT: Viewport = { dpr: 2, height: 800, width: 1280 };

export const config = (
  mode: SeatMode,
  viewport = SEAT_VIEWPORT,
  videoCodec = "avc1.42E01F"
): StreamFrame => ({
  audioCodec: "opus",
  mode,
  type: "config",
  videoCodec,
  viewport,
});

/**
 * The frames a viewer sent, decoded, but the time zone it says as it
 * connects, which a test of its own checks.
 */
export const sentFrames = (socket: FakeSocket): StreamFrame[] =>
  socket.sent
    .map((bytes) => decodeFrame(bytes).frame)
    .filter(({ type }) => type !== "time_zone");

/** A viewer connected to a Seat that has sent its `config` frame. */
export const connectedSeat = (
  mode: SeatMode,
  canvas = document.createElement("canvas"),
  viewer = new HotseatViewer()
): { viewer: HotseatViewer; canvas: HTMLCanvasElement; socket: FakeSocket } => {
  viewer.connect({ canvas, token: "tok_abc", url: STREAM_URL });
  const socket = lastSocket();
  socket.open();
  socket.receive(encodeFrame(config(mode)));
  return { canvas, socket, viewer };
};
