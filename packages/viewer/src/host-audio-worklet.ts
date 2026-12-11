/**
 * The audio worklet's module the host serves at `/viewer/audio-worklet.js`
 * for its viewer page, whose policy allows no `blob:` scripts: built by the
 * package's build into `audio_worklet.js` and committed.
 */
import {
  PROCESSOR,
  RESET,
  SAMPLE_RATE,
  registerJitterBuffer,
} from "./audio-worklet.ts";

registerJitterBuffer(PROCESSOR, RESET, SAMPLE_RATE);
