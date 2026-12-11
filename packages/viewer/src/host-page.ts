/**
 * The viewer page `hotseat up` and `hotseat open` open, built into the
 * host as one inline script: the Seat named by the page's path, streamed
 * with the token in its fragment, laid out whole in the stage, with the
 * mode it is in, a way to take the seat and hand it back, its sound, full
 * screen, and reconnecting once the host closes the stream.
 */
import type { SeatMode } from "./types.ts";
import { HotseatViewer, tokenMode } from "./viewer.ts";

/** What the page says of each mode while connected. */
const MODE_WORDS: Record<SeatMode, string> = {
  agent: "Agent",
  human: "You drive",
  observe: "Read-only",
};

/** Where the host serves the audio worklet, as the page's policy allows. */
const AUDIO_WORKLET_URL = "/viewer/audio-worklet.js";

/**
 * A viewer token is base64url parts and dots; anything else can't be one,
 * and must not reach the stream's subprotocol list.
 */
const TOKEN = /^[\w.-]{1,512}$/u;

/** The Keyboard Lock API, where the browser has it. */
interface KeyboardLock {
  lock: () => Promise<void>;
  unlock: () => void;
}

const isKeyboardLock = (value: unknown): value is KeyboardLock =>
  typeof value === "object" &&
  value !== null &&
  "lock" in value &&
  typeof value.lock === "function" &&
  "unlock" in value &&
  typeof value.unlock === "function";

const keyboard = (): KeyboardLock | undefined => {
  const lock: unknown = Reflect.get(navigator, "keyboard");
  return isKeyboardLock(lock) ? lock : undefined;
};

/** The page's element `id`, of the type the page made it. */
const byId = <T extends HTMLElement>(
  id: string,
  type: abstract new () => T
): T => {
  const found = document.querySelector(`#${id}`);
  if (!(found instanceof type)) {
    throw new TypeError(`the page has no #${id}`);
  }
  return found;
};

/** The Seat id, the page path's last segment. */
const seatIdOf = (path: string): string => {
  try {
    return decodeURIComponent(path.split("/").pop() ?? "");
  } catch {
    return "";
  }
};

/** What the page says once the host closed the stream for `reason`. */
const closedWords = (reason: string): string =>
  reason === ""
    ? "Disconnected"
    : `${reason[0]?.toUpperCase()}${reason.slice(1)}`;

const start = (): void => {
  const status = byId("status", HTMLElement);
  const pill = byId("mode-pill", HTMLElement);
  const drive = byId("drive", HTMLButtonElement);
  const reconnect = byId("reconnect", HTMLButtonElement);
  const audio = byId("audio", HTMLButtonElement);
  const fullscreen = byId("fullscreen", HTMLButtonElement);
  const stage = byId("stage", HTMLElement);
  const canvas = byId("screen", HTMLCanvasElement);
  const seatId = seatIdOf(location.pathname);
  const token = new URLSearchParams(location.hash.slice(1)).get("token") ?? "";
  // The token stays out of history, and the Referer the page never sends.
  history.replaceState(null, "", location.pathname);
  byId("status-id", HTMLElement).textContent = seatId;

  // Full screen takes the keyboard too where the browser allows it, so
  // shortcuts like Ctrl+W and Alt+Tab reach the Seat.
  fullscreen.addEventListener("click", () => {
    const change = document.fullscreenElement
      ? document.exitFullscreen()
      : document.documentElement
          .requestFullscreen()
          .then(async () => await keyboard()?.lock());
    change.catch(() => {
      // The browser refused: the page stays as it was.
    });
  });
  document.addEventListener("fullscreenchange", () => {
    const on = document.fullscreenElement !== null;
    if (!on) {
      keyboard()?.unlock();
    }
    const label = on ? "Exit full screen" : "Full screen";
    fullscreen.setAttribute("aria-label", label);
    fullscreen.title = label;
    canvas.focus();
  });

  if (!TOKEN.test(token)) {
    pill.dataset.state = "off";
    status.textContent = "This link has no valid viewer token.";
    return;
  }
  const canDrive = tokenMode(token) === "human";
  const scheme = location.protocol === "https:" ? "wss" : "ws";
  const url = `${scheme}://${location.host}/v1/seats/${encodeURIComponent(seatId)}/stream`;
  const viewer = new HotseatViewer();

  // The canvas as large as the stage holds it whole: one Seat pixel to a
  // CSS pixel once the Seat follows the stage, scaled by CSS alone while it
  // doesn't, or for someone only watching.
  let room: { width: number; height: number } | null = null;
  const place = (): void => {
    const seat = viewer.state.viewport;
    if (!seat) {
      return;
    }
    const scale = room
      ? Math.min(room.width / seat.width, room.height / seat.height)
      : 1;
    canvas.style.width = `${seat.width * scale}px`;
    canvas.style.height = `${seat.height * scale}px`;
  };
  new ResizeObserver(([entry]) => {
    if (entry) {
      const { width, height } = entry.contentRect;
      room = { height: Math.floor(height), width: Math.floor(width) };
      place();
    }
  }).observe(stage);

  const show = (): void => {
    const { closeReason, connected, mode, muted } = viewer.state;
    pill.dataset.state = connected ? mode : "off";
    if (connected) {
      status.textContent = MODE_WORDS[mode];
    } else if (closeReason === null) {
      status.textContent = "Connecting…";
    } else {
      // The host says why it closed: idle, or the token expired.
      status.textContent = closedWords(closeReason);
    }
    pill.title = status.textContent;
    reconnect.hidden = connected || closeReason === null;
    drive.hidden = !(connected && canDrive);
    drive.textContent = mode === "human" ? "Hand back" : "Take seat";
    drive.classList.toggle("secondary", mode === "human");
    const sound = muted ? "Unmute" : "Mute";
    audio.dataset.muted = String(muted);
    audio.setAttribute("aria-label", sound);
    audio.title = sound;
    place();
  };
  viewer.addEventListener("change", show);

  const connect = (): void => {
    viewer.connect({
      audioWorkletUrl: AUDIO_WORKLET_URL,
      canvas,
      readOnly: !canDrive,
      resizeTarget: stage,
      token,
      url,
    });
    show();
  };
  reconnect.addEventListener("click", () => {
    connect();
    canvas.focus();
  });
  // Browsers play sound only once the person interacts: their first click
  // on the screen or on Take seat starts it, unless they muted it.
  let userMuted = false;
  const unmuteOnInteraction = (): void => {
    if (viewer.state.muted && !userMuted) {
      viewer.setMuted(false);
    }
  };
  canvas.addEventListener("pointerdown", unmuteOnInteraction);
  audio.addEventListener("click", () => {
    userMuted = !viewer.state.muted;
    viewer.setMuted(userMuted);
    canvas.focus();
  });
  drive.addEventListener("click", () => {
    unmuteOnInteraction();
    if (viewer.state.mode === "human") {
      viewer.handBack();
    } else {
      viewer.takeOver();
    }
    canvas.focus();
  });
  connect();
};

start();
