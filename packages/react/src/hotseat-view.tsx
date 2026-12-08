import { HotseatViewer } from "@hotseat/viewer";
import type { SeatMode } from "@hotseat/viewer";
import { useEffect, useEffectEvent, useImperativeHandle, useRef } from "react";
import type { ComponentProps, Ref, RefObject } from "react";

/** What a `<HotseatView>` ref holds: the view's viewer. */
export type HotseatHandle = HotseatViewer;

export interface HotseatViewProps extends Omit<
  ComponentProps<"canvas">,
  "ref"
> {
  /** Receives the view's {@link HotseatHandle}; pass it to `useHotseat`. */
  ref?: Ref<HotseatHandle>;
  /** The Seat's stream URL. */
  url: string;
  /** A viewer token for the Seat. */
  token: string;
  /** Mute the Seat's audio. Browsers need a person's gesture to unmute. */
  muted?: boolean | undefined;
  /** Called when someone else drives the Seat. */
  onModeChange?: ((mode: SeatMode) => void) | undefined;
}

/** The view's one viewer, made the first time an effect or ref needs it. */
const viewerIn = (holder: RefObject<HotseatViewer | null>): HotseatViewer => {
  holder.current ??= new HotseatViewer();
  return holder.current;
};

/**
 * A Seat's live screen on an unstyled `<canvas>`. Other props go to the
 * canvas, so the host app sizes and styles it in its own design system.
 */
export const HotseatView = ({
  ref,
  url,
  token,
  muted,
  onModeChange,
  ...canvasProps
}: HotseatViewProps) => {
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const viewerRef = useRef<HotseatViewer>(null);

  useImperativeHandle(ref, () => viewerIn(viewerRef), []);

  useEffect(() => {
    const viewer = viewerIn(viewerRef);
    const canvas = canvasRef.current;
    if (canvas) {
      viewer.connect({ canvas, token, url });
    }
    return () => {
      viewer.close();
    };
  }, [url, token]);

  useEffect(() => {
    if (muted !== undefined) {
      viewerIn(viewerRef).setMuted(muted);
    }
  }, [muted]);

  const modeChanged = useEffectEvent((mode: SeatMode) => onModeChange?.(mode));
  useEffect(() => {
    const viewer = viewerIn(viewerRef);
    let { mode } = viewer.state;
    const listener = () => {
      if (viewer.state.mode !== mode) {
        ({ mode } = viewer.state);
        modeChanged(mode);
      }
    };
    viewer.addEventListener("change", listener);
    return () => {
      viewer.removeEventListener("change", listener);
    };
  }, []);

  return <canvas ref={canvasRef} {...canvasProps} />;
};
