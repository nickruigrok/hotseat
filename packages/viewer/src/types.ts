/** The stream's types, as `hotseat-proto` defines them. */

/** Who drives a Seat. */
export type SeatMode = "agent" | "human" | "observe";

/** A mouse button. */
export type MouseButton = "left" | "middle" | "right";

/** The Seat's virtual screen, in CSS pixels. */
export interface Viewport {
  width: number;
  height: number;
  /**
   * Device pixel ratio: the viewer's, when it asks for a screen; the scale
   * the Seat draws at, 1 or 2, when it says what it shows.
   */
  dpr: number;
}

/** How the pointer looks. */
export type CursorImage =
  | { kind: "css"; name: string }
  | { kind: "rgba"; width: number; height: number; pixels: Uint8Array };

/** Pointer or keyboard input from a viewer. */
export type InputEvent =
  | { kind: "pointer_move"; x: number; y: number }
  | { kind: "pointer_down"; x: number; y: number; button: MouseButton }
  | { kind: "pointer_up"; x: number; y: number; button: MouseButton }
  /**
   * A scroll: in pixels when `continuous` (a touchpad), otherwise in
   * 120ths of a wheel notch.
   */
  | {
      kind: "wheel";
      x: number;
      y: number;
      dx: number;
      dy: number;
      continuous: boolean;
    }
  | { kind: "key_down"; keysym: number; code: string }
  | { kind: "key_up"; keysym: number; code: string };

/** One frame of a Seat's live stream. */
export type StreamFrame =
  | {
      type: "config";
      viewport: Viewport;
      videoCodec: string;
      audioCodec: string;
      mode: SeatMode;
    }
  | {
      type: "tile";
      x: number;
      y: number;
      width: number;
      height: number;
      webp: Uint8Array;
    }
  | { type: "video"; tsUs: bigint; keyframe: boolean; h264: Uint8Array }
  | { type: "cursor"; hotX: number; hotY: number; image: CursorImage }
  | { type: "clipboard"; mime: string; data: Uint8Array }
  | { type: "audio"; tsUs: bigint; opus: Uint8Array }
  /** A file under the Seat user's home for the viewer to save. */
  | { type: "file_download"; path: string }
  | { type: "input"; event: InputEvent }
  | { type: "resize"; viewport: Viewport }
  /** Files staged for a drop on the Seat, dropped at `x`, `y`; paths are under the drop folder. */
  | { type: "file_drop"; x: number; y: number; paths: string[] }
  /** The viewer lost its picture and needs the whole screen, from a keyframe. */
  | { type: "request_keyframe" }
  /**
   * The viewer's time zone: its IANA name, or empty when unknown, and its
   * offset from UTC now in minutes east, at most 840 either way.
   */
  | { type: "time_zone"; name: string; offsetMinutes: number }
  /**
   * Whether the viewer shows the stream, as its page is shown or hidden: a
   * Seat nobody watches encodes no picture or sound.
   */
  | { type: "watch"; active: boolean }
  | { type: "mode"; mode: SeatMode; actorId: string; reason?: string };
