import { HotseatViewer, SeatClipboardEvent } from "@hotseat/viewer";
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
  /** Called when the Seat's clipboard changes. */
  onClipboard?: ((clipboard: SeatClipboardEvent) => void) | undefined;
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
  onClipboard,
  ...canvasProps
}: HotseatViewProps) => {
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const viewerRef = useRef<HotseatViewer>(null);

  useImperativeHandle(ref, () => viewerIn(viewerRef), []);

  const modeChanged = useEffectEvent((mode: SeatMode) => onModeChange?.(mode));
  const clipboardChanged = useEffectEvent((event: SeatClipboardEvent) =>
    onClipboard?.(event)
  );
  // Declared before the connection's effect, so on unmount the listeners
  // go first and closing reports no mode change to a page that is gone.
  useEffect(() => {
    const viewer = viewerIn(viewerRef);
    let { mode } = viewer.state;
    const changeListener = () => {
      if (viewer.state.mode !== mode) {
        ({ mode } = viewer.state);
        modeChanged(mode);
      }
    };
    const clipboardListener = (event: Event) => {
      if (event instanceof SeatClipboardEvent) {
        clipboardChanged(event);
      }
    };
    viewer.addEventListener("change", changeListener);
    viewer.addEventListener("clipboard", clipboardListener);
    return () => {
      viewer.removeEventListener("change", changeListener);
      viewer.removeEventListener("clipboard", clipboardListener);
    };
  }, []);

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

  return <canvas ref={canvasRef} {...canvasProps} />;
};
