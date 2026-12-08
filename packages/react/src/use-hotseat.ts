import { INITIAL_VIEWER_STATE } from "@hotseat/viewer";
import type { ViewerState } from "@hotseat/viewer";
import { useSyncExternalStore } from "react";
import type { RefObject } from "react";

import type { HotseatHandle } from "./hotseat-view.tsx";

/** A `<HotseatView>`'s state, and what a person can do with it. */
export interface HotseatControls extends ViewerState {
  setMuted: (muted: boolean) => void;
  takeOver: (reason?: string) => void;
  handBack: (options?: { note?: string }) => void;
  /** Puts text on the Seat's clipboard; `mime` defaults to plain text. */
  sendClipboard: (text: string, mime?: string) => void;
}

/**
 * The state and controls of the `<HotseatView>` that `ref` is passed to.
 * Re-renders when its connection, mode or sound changes.
 */
export const useHotseat = (
  ref: RefObject<HotseatHandle | null>
): HotseatControls => {
  const state = useSyncExternalStore(
    (onChange) => {
      const viewer = ref.current;
      viewer?.addEventListener("change", onChange);
      return () => viewer?.removeEventListener("change", onChange);
    },
    () => ref.current?.state ?? INITIAL_VIEWER_STATE,
    () => INITIAL_VIEWER_STATE
  );

  return {
    ...state,
    handBack: (options) => ref.current?.handBack(options),
    sendClipboard: (text, mime) => ref.current?.sendClipboard(text, mime),
    setMuted: (muted) => ref.current?.setMuted(muted),
    takeOver: (reason) => ref.current?.takeOver(reason),
  };
};
