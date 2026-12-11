import { MAX_DROP_PATHS } from "./frames.ts";
import type { InputEvent, StreamFrame } from "./types.ts";

/** The largest file a Seat takes, as the host checks it: 8 MiB. */
export const MAX_FILE_BYTES = 8 * 1024 * 1024;

/** The longest name of a file on the Seat, in UTF-8 bytes. */
const MAX_NAME_BYTES = 255;
/** The longest relative file path on the Seat, in UTF-8 bytes. */
const MAX_PATH_BYTES = 4096;
/** How long a downloaded file's object URL lives before revocation. */
const REVOKE_DELAY_MS = 60_000;
/** How many numbered names an upload tries before it gives up. */
const MAX_NAME_ATTEMPTS = 64;
/** What the host answers a PUT whose name is taken (`If-None-Match: *`). */
const PRECONDITION_FAILED = 412;
/**
 * The header that stages an upload for a drop: it goes to a hidden folder of
 * the Seat's own, never among the person's files, and lands only where it is
 * dropped.
 */
const DROP_HEADER = "x-hotseat-drop";
/** How many random bytes name a drop's own folder. */
const DROP_ID_BYTES = 12;
const HEX = 16;
const PNG = "image/png";
const TEXT_MIME = "text/plain;charset=utf-8";
const CONTROL_LEFT = 0xff_e3;
const SHIFT_LEFT = 0xff_e1;
const LOWER_V = 0x76;
const UPPER_V = 0x56;
// Path separators and control characters: what can't be in one segment.
// oxlint-disable-next-line no-control-regex
const UNSAFE = /[/\\\u0000-\u001F\u007F]/gu;
// Backslash or ASCII control characters forbidden anywhere in a Seat file path.
// oxlint-disable-next-line no-control-regex
const FORBIDDEN_PATH_CHAR = /[\\\u0000-\u001F\u007F]/u;
const EXTENSION = /^(?<stem>.+?)(?<extension>\.[^.]*)?$/u;
const utf8 = new TextEncoder();

const truncateUtf8 = (text: string, maxBytes: number): string => {
  let out = "";
  let bytes = 0;
  // Whole characters only, as a person reads them.
  for (const { segment } of new Intl.Segmenter().segment(text)) {
    bytes += utf8.encode(segment).length;
    if (bytes > maxBytes) {
      break;
    }
    out += segment;
  }
  return out;
};

/**
 * Whether `path` is a valid relative file path under the Seat user's home: no
 * segment empty or starting with `.`, so no hidden file is ever reached.
 */
const isValidSeatPath = (path: string): boolean => {
  const totalBytes = utf8.encode(path).length;
  if (totalBytes === 0 || totalBytes > MAX_PATH_BYTES) {
    return false;
  }
  return path.split("/").every((segment) => {
    const len = utf8.encode(segment).length;
    return (
      len > 0 &&
      len <= MAX_NAME_BYTES &&
      !segment.startsWith(".") &&
      !FORBIDDEN_PATH_CHAR.test(segment)
    );
  });
};

/** A point on the Seat's screen. */
export interface SeatPoint {
  x: number;
  y: number;
}

/**
 * The Seat's files URL for its stream URL: `wss://…/v1/seats/:id/stream`
 * is `https://…/v1/seats/:id/files`.
 */
export const filesUrl = (streamUrl: string): string => {
  const url = new URL(streamUrl);
  url.protocol = url.protocol === "wss:" ? "https:" : "http:";
  url.pathname = url.pathname.replace(/\/stream$/u, "/files");
  url.search = "";
  url.hash = "";
  return url.href;
};

/**
 * A file's name as one segment of a path on the Seat: separators and control
 * characters as `_`, leading dots dropped so it is never hidden, `.` or `..`,
 * at most 255 bytes, and never empty.
 */
export const safeName = (name: string): string => {
  const shown = name.replaceAll(UNSAFE, "_").replace(/^\.+/u, "");
  const safe = truncateUtf8(shown, MAX_NAME_BYTES);
  return safe === "" ? "file" : safe;
};

/** A fresh folder name for one drop's files, so drops never meet. */
const dropFolder = (): string =>
  [...globalThis.crypto.getRandomValues(new Uint8Array(DROP_ID_BYTES))]
    .map((byte) => byte.toString(HEX).padStart(2, "0"))
    .join("");

/**
 * `name` numbered `count`: ` (2)`, ` (3)`… before its extension, kept
 * within 255 bytes. The first is the name as it is.
 */
const numbered = (name: string, count: number): string => {
  if (count < 2) {
    return name;
  }
  const { stem = name, extension = "" } = EXTENSION.exec(name)?.groups ?? {};
  const suffix = ` (${count})`;
  const suffixBytes = utf8.encode(suffix).length;
  const extBytes = utf8.encode(extension).length;
  const keptExt = extBytes + suffixBytes < MAX_NAME_BYTES ? extension : "";
  const keptExtBytes = keptExt === "" ? 0 : extBytes;
  const keptStem = truncateUtf8(
    stem,
    Math.max(0, MAX_NAME_BYTES - suffixBytes - keptExtBytes)
  );
  return `${keptStem}${suffix}${keptExt}`;
};

/** The first number that makes each of `names` unique among them. */
const firstCounts = (names: readonly string[]): number[] => {
  const taken = new Set<string>();
  return names.map((name) => {
    let count = 1;
    while (taken.has(numbered(name, count))) {
      count += 1;
    }
    taken.add(numbered(name, count));
    return count;
  });
};

/** A path on the Seat as a URL path, each segment escaped. */
const urlPath = (path: string): string =>
  path.split("/").map(encodeURIComponent).join("/");

const bearer = (token: string): Record<string, string> => ({
  authorization: `Bearer ${token}`,
});

/**
 * Stages `file` for a drop as `name` numbered from `first` in the drop's own
 * `folder`, never over a file already there: a taken name moves on to the
 * next number. Returns the path it took, under the drop folder.
 */
const uploadFile = async (
  base: string,
  token: string,
  file: File,
  {
    folder,
    name,
    first,
    signal,
  }: { folder: string; name: string; first: number; signal: AbortSignal }
): Promise<string | null> => {
  for (let count = first; count < first + MAX_NAME_ATTEMPTS; count += 1) {
    const candidate = `${folder}/${numbered(name, count)}`;
    // oxlint-disable-next-line no-await-in-loop -- each name waits on the last
    const response = await fetch(`${base}/${urlPath(candidate)}`, {
      body: file,
      headers: {
        ...bearer(token),
        "if-none-match": "*",
        [DROP_HEADER]: "1",
      },
      method: "PUT",
      signal,
    });
    if (response.status !== PRECONDITION_FAILED) {
      return response.ok ? candidate : null;
    }
  }
  return null;
};

/**
 * Stages `files` for one drop on the Seat at `base`, in a folder of the drop's
 * own, each under a safe name unique among them, and returns the paths staged:
 * none over {@link MAX_FILE_BYTES}, and no more than one drop carries. They
 * land only where they are dropped, never among the person's files first.
 */
export const uploadFiles = async (
  base: string,
  token: string,
  files: readonly File[],
  signal: AbortSignal
): Promise<string[]> => {
  const fitting = files
    .filter((file) => file.size <= MAX_FILE_BYTES)
    .slice(0, MAX_DROP_PATHS);
  const names = fitting.map((file) => safeName(file.name));
  const counts = firstCounts(names);
  const folder = dropFolder();
  const uploaded = await Promise.all(
    fitting.map(async (file, index) => {
      try {
        const name = names[index] ?? "file";
        const first = counts[index] ?? 1;
        return await uploadFile(base, token, file, {
          first,
          folder,
          name,
          signal,
        });
      } catch {
        return null;
      }
    })
  );
  return uploaded.filter((path) => path !== null);
};

/**
 * Saves the Seat's file at `path` to the person's computer. The token goes as
 * the request's bearer, never in a URL: the file is fetched, then saved from
 * a short-lived object URL.
 */
export const saveFile = async (
  base: string,
  token: string,
  path: string
): Promise<void> => {
  if (!isValidSeatPath(path)) {
    throw new Error(`invalid Seat file path: ${path}`);
  }
  const response = await fetch(`${base}/${urlPath(path)}?download=1`, {
    headers: bearer(token),
  });
  if (!response.ok) {
    throw new Error(`the Seat answered ${response.status} for ${path}`);
  }
  const href = URL.createObjectURL(await response.blob());
  const link = document.createElement("a");
  link.href = href;
  link.download = path.split("/").at(-1) ?? path;
  link.click();
  setTimeout(() => {
    URL.revokeObjectURL(href);
  }, REVOKE_DELAY_MS);
};

/**
 * The page's clipboard, as far as the browser has it: none on a page that
 * isn't served securely, and only some of its methods in some browsers.
 */
const pageClipboard = (): Partial<Clipboard> | undefined =>
  globalThis.navigator.clipboard;

/**
 * Puts the Seat's clipboard on the page's: text as text, a PNG as an image.
 * A browser that refuses, or lacks the API, keeps its own.
 */
export const copyToPage = (mime: string, data: Uint8Array): void => {
  const clipboard = pageClipboard();
  let written: Promise<void> | undefined;
  if (mime.toLowerCase().startsWith("text/")) {
    written = clipboard?.writeText?.(new TextDecoder().decode(data));
  } else if (mime === PNG && typeof ClipboardItem !== "undefined") {
    const image = blobOf(data, PNG);
    written = clipboard?.write?.([new ClipboardItem({ [PNG]: image })]);
  }
  written?.catch(() => {
    // No permission, or the page lost focus: the person copies again.
  });
};

/**
 * `bytes` as a `Blob` of `type`, without copying them first where they are
 * a view of an `ArrayBuffer`, as a frame's fields are.
 */
export const blobOf = (bytes: Uint8Array, type: string): Blob => {
  const { buffer, byteOffset, length } = bytes;
  const part =
    buffer instanceof ArrayBuffer
      ? new Uint8Array(buffer, byteOffset, length)
      : new Uint8Array(bytes);
  return new Blob([part], { type });
};

/** Whether this is a Mac, where Command, not Control, pastes. */
const onMac = (): boolean =>
  /Mac|iPhone|iPad/u.test(globalThis.navigator.platform);

/**
 * What a key press does for pasting: `native` lets the browser paste, which
 * fires `paste` on the canvas; `read` reads the page's clipboard first,
 * for Control+V on a Mac and any paste in full screen, where the keyboard
 * is locked to the Seat and the browser doesn't paste. `null` for any
 * other key.
 */
export const pasteKey = (event: KeyboardEvent): "native" | "read" | null => {
  if (event.altKey || event.key.toLowerCase() !== "v") {
    return null;
  }
  const shortcut = onMac() ? event.metaKey : event.ctrlKey;
  if (shortcut && event.target instanceof Node) {
    const fullscreen = event.target.ownerDocument?.fullscreenElement ?? null;
    if (fullscreen === null) {
      return "native";
    }
  }
  return shortcut || event.ctrlKey ? "read" : null;
};

const textClip = (text: string): { mime: string; data: Uint8Array } => ({
  data: new TextEncoder().encode(text),
  mime: TEXT_MIME,
});

const bytesOf = async (blob: Blob): Promise<Uint8Array> =>
  new Uint8Array(await blob.arrayBuffer());

/** The page's clipboard, read through the Clipboard API if it lets us. */
const readClipboard = async (): Promise<{
  mime: string;
  data: Uint8Array;
} | null> => {
  const clipboard = pageClipboard();
  try {
    // What was copied last is the first item.
    const [item] = (await clipboard?.read?.()) ?? [];
    const types = item?.types ?? [];
    if (item && types.includes(PNG)) {
      return { data: await bytesOf(await item.getType(PNG)), mime: PNG };
    }
    if (item && types.includes("text/plain")) {
      const text = await item.getType("text/plain");
      return textClip(await text.text());
    }
  } catch {
    // No permission: the text alone may still be readable.
  }
  try {
    const text = (await clipboard?.readText?.()) ?? "";
    return text === "" ? null : textClip(text);
  } catch {
    return null;
  }
};

/** An image as PNG bytes: as it is when it already is one. */
const pngOf = async (image: File): Promise<Uint8Array | null> => {
  if (image.type === PNG) {
    return await bytesOf(image);
  }
  try {
    const bitmap = await createImageBitmap(image);
    let canvas: OffscreenCanvas;
    try {
      canvas = new OffscreenCanvas(bitmap.width, bitmap.height);
      canvas.getContext("2d")?.drawImage(bitmap, 0, 0);
    } finally {
      bitmap.close();
    }
    return await bytesOf(await canvas.convertToBlob({ type: PNG }));
  } catch {
    return null;
  }
};

export interface TransferOptions {
  /** Whether a person drives the Seat. */
  driving: () => boolean;
  /** Whether the person holds Control down on the Seat. */
  controlHeld: () => boolean;
  /** Whether the person holds Shift down on the Seat. */
  shiftHeld: () => boolean;
  /** Where a pointer event is on the Seat's screen. */
  seatPoint: (event: MouseEvent) => SeatPoint | null;
  /** Where the pointer last moved on the Seat's screen. */
  lastPoint: () => SeatPoint;
  send: (frame: StreamFrame) => void;
  /** The Seat's files URL, which uploads go to. */
  files: string;
  /** The viewer token, the uploads' bearer. */
  token: string;
  /**
   * Removes every listener when aborted, and drops what a paste or upload
   * still in flight would send: it belongs to this connection alone.
   */
  signal: AbortSignal;
}

/**
 * Moves files and the clipboard from the page to the Seat while a person
 * drives it: files dropped on the canvas or pasted are uploaded and dropped
 * on the Seat's screen, and a pasted image or text goes to the Seat's
 * clipboard, then pastes there with Control+V.
 */
export const forwardTransfers = (
  canvas: HTMLCanvasElement,
  {
    controlHeld,
    shiftHeld,
    driving: drives,
    seatPoint,
    lastPoint,
    send,
    files,
    token,
    signal,
  }: TransferOptions
): void => {
  const options = { signal };
  // Checked again after every wait: the viewer may have moved to another Seat.
  const driving = (): boolean => !signal.aborted && drives();

  const sendSafely = (frame: StreamFrame): void => {
    try {
      send(frame);
    } catch {
      // Over the stream's frame limit: the Seat keeps its clipboard.
    }
  };
  const key = (
    kind: InputEvent["kind"],
    code: string,
    keysym: number
  ): void => {
    if (kind === "key_down" || kind === "key_up") {
      send({ event: { code, keysym, kind }, type: "input" });
    }
  };
  /**
   * Pastes in the Seat's focused app, as Control+Shift+V when `shift` is
   * held: apps paste without formatting then, and terminals paste. The
   * Seat reads modifiers from the keys held, not from the keysym, so Shift
   * is pressed as a key. A Control or Shift the person holds stays down:
   * only one the viewer pressed itself is released.
   */
  const pressPaste = (shift: boolean): void => {
    const pressControl = !controlHeld();
    const pressShift = shift && !shiftHeld();
    if (pressControl) {
      key("key_down", "ControlLeft", CONTROL_LEFT);
    }
    if (pressShift) {
      key("key_down", "ShiftLeft", SHIFT_LEFT);
    }
    const keysym = shift ? UPPER_V : LOWER_V;
    key("key_down", "KeyV", keysym);
    key("key_up", "KeyV", keysym);
    if (pressShift) {
      key("key_up", "ShiftLeft", SHIFT_LEFT);
    }
    if (pressControl) {
      key("key_up", "ControlLeft", CONTROL_LEFT);
    }
  };
  /** Puts a clipboard on the Seat's and pastes it there. */
  const paste = (
    clip: { mime: string; data: Uint8Array } | null,
    shift: boolean
  ): void => {
    if (!driving()) {
      return;
    }
    if (clip) {
      sendSafely({ ...clip, type: "clipboard" });
    }
    pressPaste(shift);
  };
  const pasteImage = async (image: File, shift: boolean): Promise<void> => {
    const png = await pngOf(image);
    paste(
      png && png.length <= MAX_FILE_BYTES ? { data: png, mime: PNG } : null,
      shift
    );
  };
  const pasteRead = async (shift: boolean): Promise<void> => {
    paste(await readClipboard(), shift);
  };
  /**
   * Whether Shift is held with the paste key the browser pastes for, from
   * its press, repeats included, until a key comes up or the canvas loses
   * focus: the `paste` event doesn't say, and a paste from a menu after it
   * has no Shift. Not cleared in a microtask: the browser's `paste` comes
   * after the `keydown` listeners, and their microtasks, have run.
   */
  let nativeShift = false;
  const drop = async (at: SeatPoint, dropped: File[]): Promise<void> => {
    const paths = await uploadFiles(files, token, dropped, signal);
    if (paths.length > 0 && driving()) {
      send({ paths, type: "file_drop", ...at });
    }
  };

  const dragging = (event: DragEvent): boolean =>
    driving() && (event.dataTransfer?.types.includes("Files") ?? false);
  for (const type of ["dragenter", "dragover"] as const) {
    canvas.addEventListener(
      type,
      (event) => {
        if (!dragging(event)) {
          return;
        }
        event.preventDefault();
        if (event.dataTransfer) {
          event.dataTransfer.dropEffect = "copy";
        }
        canvas.dataset.dropActive = "true";
      },
      options
    );
  }
  canvas.addEventListener(
    "dragleave",
    () => {
      delete canvas.dataset.dropActive;
    },
    options
  );
  canvas.addEventListener(
    "drop",
    (event) => {
      delete canvas.dataset.dropActive;
      const dropped = [...(event.dataTransfer?.files ?? [])];
      if (!driving() || dropped.length === 0) {
        return;
      }
      event.preventDefault();
      void drop(seatPoint(event) ?? lastPoint(), dropped);
    },
    options
  );

  canvas.addEventListener(
    "paste",
    (event) => {
      if (!driving()) {
        return;
      }
      event.preventDefault();
      const shift = nativeShift;
      const data = event.clipboardData;
      const pasted = [...(data?.files ?? [])];
      const image = pasted.find((file) => file.type.startsWith("image/"));
      const text = data?.getData("text/plain") ?? "";
      if (pasted.some((file) => !file.type.startsWith("image/"))) {
        void drop(lastPoint(), pasted);
      } else if (image) {
        void pasteImage(image, shift);
      } else if (text !== "") {
        paste(textClip(text), shift);
      }
    },
    options
  );
  canvas.addEventListener(
    "keydown",
    (event) => {
      const kind = driving() ? pasteKey(event) : null;
      nativeShift = kind === "native" && event.shiftKey;
      if (kind !== "read" || event.repeat) {
        return;
      }
      event.preventDefault();
      void pasteRead(event.shiftKey);
    },
    options
  );
  const forgetShift = (): void => {
    nativeShift = false;
  };
  canvas.addEventListener("keyup", forgetShift, options);
  canvas.addEventListener("blur", forgetShift, options);
};
