import {
  afterEach,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from "vite-plus/test";

import { SeatFileDownloadEvent } from "../src/file-download-event.ts";
import { encodeFrame } from "../src/frames.ts";
import { MAX_FILE_BYTES } from "../src/transfer.ts";
import type { SeatMode, StreamFrame } from "../src/types.ts";
import type { HotseatViewer } from "../src/viewer.ts";
import { FakeSocket } from "./fake-socket.ts";
import { connectedSeat, sentFrames } from "./seat.ts";

const FILES = "https://hotseat.test/v1/seats/seat_1/files";
/** The folder a drop's files are staged in, from the random bytes stubbed. */
const DROP = "ab".repeat(12);

/** Makes the random bytes a drop's folder is named after all `0xab`. */
const stubRandom = (): void => {
  vi.spyOn(globalThis.crypto, "getRandomValues").mockImplementation(
    <T extends ArrayBufferView | null>(array: T): T => {
      if (array instanceof Uint8Array) {
        array.fill(0xab);
      }
      return array;
    }
  );
};
const PNG_BYTES = new Uint8Array([0x89, 0x50, 0x4e, 0x47]);

/** The Seat is 1280×800; the page lays its canvas out at half that size. */
const seatOnPage = (
  mode: SeatMode,
  viewer?: HotseatViewer
): ReturnType<typeof connectedSeat> => {
  const canvas = document.createElement("canvas");
  document.body.append(canvas);
  vi.spyOn(canvas, "getBoundingClientRect").mockReturnValue(
    new DOMRect(0, 0, 640, 400)
  );
  return connectedSeat(mode, canvas, viewer);
};

/** Lets every pending promise and task run. */
const settle = async (): Promise<void> => {
  const { promise, resolve } = Promise.withResolvers<undefined>();
  setTimeout(resolve, 0);
  await promise;
};

type Fetch = typeof globalThis.fetch;
type FakeFetch = ReturnType<typeof vi.fn<Fetch>>;

/**
 * The browser's `fetch`, the viewer's way to the host's files: each request
 * answered with the next of `statuses`, then the last one again.
 */
const fakeFetch = (statuses = [200], body = "{}"): FakeFetch => {
  const fetch = vi.fn<Fetch>();
  const answer = (status: number): Response => new Response(body, { status });
  for (const status of statuses.slice(0, -1)) {
    fetch.mockResolvedValueOnce(answer(status));
  }
  fetch.mockResolvedValue(answer(statuses.at(-1) ?? 200));
  vi.stubGlobal("fetch", fetch);
  return fetch;
};

const calls = (
  fetch: FakeFetch
): {
  url: string;
  method: string;
  authorization: string | null;
  drop: string | null;
  ifNoneMatch: string | null;
}[] =>
  fetch.mock.calls.map(([input, init]) => {
    const headers = new Headers(init?.headers);
    return {
      authorization: headers.get("authorization"),
      drop: headers.get("x-hotseat-drop"),
      ifNoneMatch: headers.get("if-none-match"),
      method: init?.method ?? "GET",
      url: input instanceof Request ? input.url : input.toString(),
    };
  });

/** The frames the viewer sent but its screen size. */
const sent = (socket: FakeSocket): StreamFrame[] =>
  sentFrames(socket).filter((frame) => frame.type !== "resize");

/** The test DOM has no `DragEvent`: a drag of `files` at a point. */
const drag = (
  type: string,
  files: File[],
  { clientX = 0, clientY = 0 } = {}
): Event => {
  const event = new Event(type, { cancelable: true });
  Object.defineProperties(event, {
    clientX: { value: clientX },
    clientY: { value: clientY },
    dataTransfer: {
      value: { dropEffect: "none", files, types: ["Files"] },
    },
  });
  return event;
};

const file = (name: string, size = 3, type = "text/plain"): File => {
  const made = new File(["abc"], name, { type });
  Object.defineProperty(made, "size", { value: size });
  return made;
};

const key = (
  kind: "key_down" | "key_up",
  code: string,
  keysym: number
): StreamFrame => ({ event: { code, keysym, kind }, type: "input" });

/** Text put on the Seat's clipboard. */
const clip = (text: string): StreamFrame => ({
  data: new TextEncoder().encode(text),
  mime: "text/plain;charset=utf-8",
  type: "clipboard",
});

/** Control+V, as the viewer presses it on the Seat. */
const CONTROL_V: StreamFrame[] = [
  key("key_down", "ControlLeft", 0xff_e3),
  key("key_down", "KeyV", 0x76),
  key("key_up", "KeyV", 0x76),
  key("key_up", "ControlLeft", 0xff_e3),
];

describe("files dropped on the canvas", () => {
  beforeEach(() => {
    vi.stubGlobal("WebSocket", FakeSocket);
    stubRandom();
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    FakeSocket.opened.length = 0;
    document.body.replaceChildren();
  });

  it("are staged under safe, unique names and dropped where they land", async () => {
    const fetch = fakeFetch();
    const { canvas, socket } = seatOnPage("human");
    const files = [
      file("q1 report.pdf"),
      file("q1 report.pdf"),
      file("../etc/passwd"),
      file("huge.bin", MAX_FILE_BYTES + 1),
    ];

    const over = drag("dragover", files);
    canvas.dispatchEvent(over);
    const shown = canvas.dataset.dropActive;
    const dropped = drag("drop", files, { clientX: 320, clientY: 100 });
    canvas.dispatchEvent(dropped);
    expect({
      afterDrop: canvas.dataset.dropActive,
      prevented: [over.defaultPrevented, dropped.defaultPrevented],
      shown,
    }).toStrictEqual({
      afterDrop: undefined,
      prevented: [true, true],
      shown: "true",
    });
    await vi.waitFor(() => {
      expect(sent(socket)).toHaveLength(1);
    });

    expect(calls(fetch)).toStrictEqual(
      ["q1%20report.pdf", "q1%20report%20(2).pdf", "_etc_passwd"].map(
        (name) => ({
          authorization: "Bearer tok_abc",
          drop: "1",
          ifNoneMatch: "*",
          method: "PUT",
          url: `${FILES}/${DROP}/${name}`,
        })
      )
    );
    expect(sent(socket)).toStrictEqual([
      {
        paths: [
          `${DROP}/q1 report.pdf`,
          `${DROP}/q1 report (2).pdf`,
          `${DROP}/_etc_passwd`,
        ],
        type: "file_drop",
        x: 640,
        y: 200,
      },
    ]);
  });

  it("drops only the files the host took", async () => {
    fakeFetch([500, 200]);
    const { canvas, socket } = seatOnPage("human");
    canvas.dispatchEvent(drag("drop", [file("a.txt"), file("b.txt")]));
    await vi.waitFor(() => {
      expect(sent(socket)).toStrictEqual([
        { paths: [`${DROP}/b.txt`], type: "file_drop", x: 0, y: 0 },
      ]);
    });
  });

  it("never replace a file on the Seat: a taken name moves to the next number", async () => {
    const fetch = fakeFetch([412, 412, 200]);
    const { canvas, socket } = seatOnPage("human");
    canvas.dispatchEvent(drag("drop", [file("notes.txt")]));
    await vi.waitFor(() => {
      expect(sent(socket)).toStrictEqual([
        { paths: [`${DROP}/notes (3).txt`], type: "file_drop", x: 0, y: 0 },
      ]);
    });
    expect(
      calls(fetch).map(({ url, ifNoneMatch }) => ({ ifNoneMatch, url }))
    ).toStrictEqual(
      ["notes.txt", "notes%20(2).txt", "notes%20(3).txt"].map((name) => ({
        ifNoneMatch: "*",
        url: `${FILES}/${DROP}/${name}`,
      }))
    );
  });

  it("gives up on a file once every numbered name is taken", async () => {
    const fetch = fakeFetch([412]);
    const { canvas, socket } = seatOnPage("human");
    canvas.dispatchEvent(drag("drop", [file("notes.txt")]));
    await vi.waitFor(() => {
      expect(fetch).toHaveBeenCalledTimes(64);
    });
    await settle();
    expect(fetch).toHaveBeenCalledTimes(64);
    expect(sent(socket)).toStrictEqual([]);
  });

  it("send nothing to the next Seat the viewer connects to", async () => {
    const answer = Promise.withResolvers<Response>();
    const fetch = vi.fn<Fetch>().mockReturnValue(answer.promise);
    vi.stubGlobal("fetch", fetch);
    const first = seatOnPage("human");
    first.canvas.dispatchEvent(drag("drop", [file("a.txt")]));
    const next = seatOnPage("human", first.viewer);
    next.socket.sent.length = 0;

    answer.resolve(new Response("{}", { status: 200 }));
    await settle();
    expect(fetch.mock.calls[0]?.[1]?.signal?.aborted).toBeTruthy();
    expect(sentFrames(next.socket)).toStrictEqual([]);
  });

  it("are left to the page while the agent drives", () => {
    const fetch = fakeFetch();
    const { canvas, socket } = seatOnPage("agent");
    const over = drag("dragover", [file("a.txt")]);
    canvas.dispatchEvent(over);
    const dropped = drag("drop", [file("a.txt")]);
    canvas.dispatchEvent(dropped);
    expect({
      active: canvas.dataset.dropActive,
      prevented: [over.defaultPrevented, dropped.defaultPrevented],
    }).toStrictEqual({ active: undefined, prevented: [false, false] });
    expect(fetch).not.toHaveBeenCalled();
    expect(sent(socket)).toStrictEqual([]);
  });
});

describe("a file the Seat offers", () => {
  beforeEach(() => {
    vi.stubGlobal("WebSocket", FakeSocket);
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    FakeSocket.opened.length = 0;
  });

  it("is saved with the token as its bearer, never in a URL", async () => {
    const fetch = fakeFetch([200], "%PDF");
    vi.spyOn(URL, "createObjectURL").mockReturnValue(
      "blob:https://hotseat.test/1"
    );
    const revoke = vi.spyOn(URL, "revokeObjectURL").mockReturnValue();
    const saved: { href: string; download: string }[] = [];
    vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(
      function save(this: HTMLAnchorElement) {
        saved.push({ download: this.download, href: this.href });
      }
    );
    const { viewer, socket } = seatOnPage("human");
    const offered = vi.fn<(event: Event) => void>();
    viewer.addEventListener("filedownload", offered);

    socket.receive(
      encodeFrame({ path: "reports/q1 final.pdf", type: "file_download" })
    );
    await vi.waitFor(() => {
      expect(saved).toHaveLength(1);
    });
    // Revocation is deferred so browsers don't abort the save mid-flight.
    expect(revoke).not.toHaveBeenCalled();

    expect(
      offered.mock.calls.map(
        ([event]) => event instanceof SeatFileDownloadEvent && event.path
      )
    ).toStrictEqual(["reports/q1 final.pdf"]);
    expect(calls(fetch)).toStrictEqual([
      {
        authorization: "Bearer tok_abc",
        drop: null,
        ifNoneMatch: null,
        method: "GET",
        url: `${FILES}/reports/q1%20final.pdf?download=1`,
      },
    ]);
    expect(saved).toStrictEqual([
      { download: "q1 final.pdf", href: "blob:https://hotseat.test/1" },
    ]);
  });

  it("ignores downloads while not driving and refuses traversal paths", async () => {
    const fetch = fakeFetch([200], "secret");
    const { viewer, socket } = seatOnPage("agent");
    socket.receive(encodeFrame({ path: "q1.pdf", type: "file_download" }));
    expect(fetch).not.toHaveBeenCalled();

    await expect(
      viewer.downloadFile("../../other/files/secret.txt")
    ).rejects.toThrow("invalid");
    await expect(viewer.downloadFile(".ssh/id_ed25519")).rejects.toThrow(
      "invalid"
    );
    await expect(viewer.downloadFile("Documents/.env")).rejects.toThrow(
      "invalid"
    );
    expect(fetch).not.toHaveBeenCalled();
  });

  it("deduplicates repeated 255-byte filenames without hanging", async () => {
    const fetch = fakeFetch([200, 200, 200]);
    const { canvas, socket } = seatOnPage("human");
    const long = "a".repeat(255);
    canvas.dispatchEvent(
      drag("drop", [file(long), file(long), file(long)], {
        clientX: 10,
        clientY: 10,
      })
    );
    await vi.waitFor(() => {
      expect(sent(socket)).toHaveLength(1);
    });
    expect(fetch).toHaveBeenCalledTimes(3);
    const [drop] = sent(socket);
    const paths = drop?.type === "file_drop" ? drop.paths : [];
    expect(new Set(paths).size).toBe(3);
    expect(
      paths.every(
        (path) => new TextEncoder().encode(path.split("/").at(-1)).length <= 255
      )
    ).toBeTruthy();
  });

  it("is left to a listener that takes it", async () => {
    const fetch = fakeFetch([404], "gone");
    const { viewer, socket } = seatOnPage("human");
    viewer.addEventListener("filedownload", (event) => {
      event.preventDefault();
    });
    socket.receive(encodeFrame({ path: "q1.pdf", type: "file_download" }));
    expect(fetch).not.toHaveBeenCalled();
    // Which saves it itself, or hears why it can't.
    await expect(viewer.downloadFile("q1.pdf")).rejects.toThrow("404");
  });
});

describe("the clipboard, while a person drives", () => {
  const clipboard = {
    read: vi.fn<() => Promise<ClipboardItem[]>>(),
    readText: vi.fn<() => Promise<string>>(),
    write: vi.fn<(items: ClipboardItem[]) => Promise<void>>(),
    writeText: vi.fn<(text: string) => Promise<void>>(),
  };

  beforeEach(() => {
    vi.stubGlobal("WebSocket", FakeSocket);
    vi.stubGlobal("navigator", {
      clipboard,
      platform: "Linux x86_64",
    });
    for (const method of Object.values(clipboard)) {
      method.mockReset();
    }
    clipboard.write.mockResolvedValue();
    clipboard.writeText.mockResolvedValue();
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    FakeSocket.opened.length = 0;
    document.body.replaceChildren();
  });

  it("copies what an app on the Seat copies to the page, while it has focus", async () => {
    const focus = vi.spyOn(document, "hasFocus").mockReturnValue(true);
    const { socket } = seatOnPage("human");
    socket.receive(
      encodeFrame({
        data: new TextEncoder().encode("from the Seat"),
        mime: "text/plain;charset=utf-8",
        type: "clipboard",
      })
    );
    socket.receive(
      encodeFrame({ data: PNG_BYTES, mime: "image/png", type: "clipboard" })
    );
    const [items] = clipboard.write.mock.calls[0] ?? [[]];
    const image = await items[0]?.getType("image/png");
    expect(new Uint8Array((await image?.arrayBuffer()) ?? [])).toStrictEqual(
      PNG_BYTES
    );

    // Without focus, or while the agent drives, the page keeps its own.
    focus.mockReturnValue(false);
    socket.receive(
      encodeFrame({
        data: new TextEncoder().encode("later"),
        mime: "text/plain",
        type: "clipboard",
      })
    );
    expect(clipboard.writeText).toHaveBeenCalledExactlyOnceWith(
      "from the Seat"
    );
  });

  it("never copies to the page while the agent drives", () => {
    vi.spyOn(document, "hasFocus").mockReturnValue(true);
    const { socket } = seatOnPage("agent");
    socket.receive(
      encodeFrame({
        data: new TextEncoder().encode("from the Seat"),
        mime: "text/plain",
        type: "clipboard",
      })
    );
    expect(clipboard.writeText).not.toHaveBeenCalled();
  });

  it("leaves the paste shortcut to the browser and pastes what it gives", () => {
    const { canvas, socket } = seatOnPage("human");
    const press = new KeyboardEvent("keydown", {
      cancelable: true,
      code: "KeyV",
      ctrlKey: true,
      key: "v",
    });
    canvas.dispatchEvent(press);
    expect(press.defaultPrevented).toBeFalsy();
    expect(sent(socket)).toStrictEqual([]);

    const data = new DataTransfer();
    data.setData("text/plain", "from the page");
    const pasted = new ClipboardEvent("paste", {
      cancelable: true,
      clipboardData: data,
    });
    canvas.dispatchEvent(pasted);
    expect(pasted.defaultPrevented).toBeTruthy();
    expect(sent(socket)).toStrictEqual([
      {
        data: new TextEncoder().encode("from the page"),
        mime: "text/plain;charset=utf-8",
        type: "clipboard",
      },
      ...CONTROL_V,
    ]);
  });

  it("pastes a copied image as a PNG, and copied files as a drop", async () => {
    const fetch = fakeFetch();
    const { canvas, socket } = seatOnPage("human");
    vi.useFakeTimers({ toFake: ["requestAnimationFrame"] });
    try {
      canvas.dispatchEvent(
        new PointerEvent("pointermove", { clientX: 64, clientY: 40 })
      );
      // The first move goes at once; the frame ends its quiet time.
      vi.advanceTimersToNextFrame();
    } finally {
      vi.useRealTimers();
    }
    socket.sent.length = 0;
    const paste = (files: File[]): void => {
      const data = new DataTransfer();
      for (const pasted of files) {
        data.items.add(pasted);
      }
      canvas.dispatchEvent(
        new ClipboardEvent("paste", { cancelable: true, clipboardData: data })
      );
    };

    paste([new File([PNG_BYTES], "image.png", { type: "image/png" })]);
    await vi.waitFor(() => {
      expect(sent(socket)).toStrictEqual([
        { data: PNG_BYTES, mime: "image/png", type: "clipboard" },
        ...CONTROL_V,
      ]);
    });

    socket.sent.length = 0;
    stubRandom();
    paste([file("notes.txt")]);
    await vi.waitFor(() => {
      expect(sent(socket)).toStrictEqual([
        { paths: [`${DROP}/notes.txt`], type: "file_drop", x: 128, y: 80 },
      ]);
    });
    expect(calls(fetch).map(({ url }) => url)).toStrictEqual([
      `${FILES}/${DROP}/notes.txt`,
    ]);
  });

  it("reads the page's clipboard for Control+V on a Mac, then pastes", async () => {
    vi.stubGlobal("navigator", { clipboard, platform: "MacIntel" });
    clipboard.read.mockRejectedValue(new Error("denied"));
    clipboard.readText.mockResolvedValue("read");
    const { canvas, socket } = seatOnPage("human");
    const press = new KeyboardEvent("keydown", {
      cancelable: true,
      code: "KeyV",
      ctrlKey: true,
      key: "v",
    });
    canvas.dispatchEvent(press);
    expect(press.defaultPrevented).toBeTruthy();
    await vi.waitFor(() => {
      expect(sent(socket)).toStrictEqual([
        {
          data: new TextEncoder().encode("read"),
          mime: "text/plain;charset=utf-8",
          type: "clipboard",
        },
        ...CONTROL_V,
      ]);
    });
  });

  it("pastes with Shift as Control+Shift+V, read or native, and a menu's paste without it", async () => {
    vi.stubGlobal("navigator", { clipboard, platform: "Linux x86_64" });
    clipboard.read.mockRejectedValue(new Error("denied"));
    clipboard.readText.mockResolvedValue("read");
    const { canvas, socket } = seatOnPage("human");
    const shiftV = { code: "KeyV", ctrlKey: true, key: "V", shiftKey: true };
    const pasteEvent = (text: string): void => {
      const data = new DataTransfer();
      data.setData("text/plain", text);
      canvas.dispatchEvent(
        new ClipboardEvent("paste", { cancelable: true, clipboardData: data })
      );
    };
    // The Seat reads Shift from the keys held, so the viewer presses it.
    const controlShiftV = [
      key("key_down", "ControlLeft", 0xff_e3),
      key("key_down", "ShiftLeft", 0xff_e1),
      key("key_down", "KeyV", 0x56),
      key("key_up", "KeyV", 0x56),
      key("key_up", "ShiftLeft", 0xff_e1),
      key("key_up", "ControlLeft", 0xff_e3),
    ];
    // The browser pastes Control+Shift+V itself, firing `paste`, and again
    // as the key repeats.
    canvas.dispatchEvent(new KeyboardEvent("keydown", shiftV));
    pasteEvent("native");
    canvas.dispatchEvent(
      new KeyboardEvent("keydown", { ...shiftV, repeat: true })
    );
    pasteEvent("again");
    canvas.dispatchEvent(new KeyboardEvent("keyup", shiftV));
    // A paste from the page's menu after it presses no Shift.
    pasteEvent("menu");
    expect(sent(socket)).toStrictEqual([
      clip("native"),
      ...controlShiftV,
      clip("again"),
      ...controlShiftV,
      clip("menu"),
      ...CONTROL_V,
    ]);

    // Nor after the canvas lost focus with the keys still down.
    socket.sent.length = 0;
    canvas.dispatchEvent(new KeyboardEvent("keydown", shiftV));
    canvas.dispatchEvent(new FocusEvent("blur"));
    pasteEvent("menu");
    expect(sent(socket)).toStrictEqual([clip("menu"), ...CONTROL_V]);

    // Control+Shift+V on a Mac: the viewer reads the clipboard itself.
    socket.sent.length = 0;
    vi.stubGlobal("navigator", { clipboard, platform: "MacIntel" });
    canvas.dispatchEvent(
      new KeyboardEvent("keydown", { cancelable: true, ...shiftV })
    );
    await vi.waitFor(() => {
      expect(sent(socket)).toStrictEqual([clip("read"), ...controlShiftV]);
    });
  });

  it("keeps a Shift the person holds down when it pastes with Shift", () => {
    const { canvas, socket } = seatOnPage("human");
    canvas.dispatchEvent(
      new KeyboardEvent("keydown", {
        code: "ShiftLeft",
        key: "Shift",
        shiftKey: true,
      })
    );
    canvas.dispatchEvent(
      new KeyboardEvent("keydown", {
        code: "KeyV",
        ctrlKey: true,
        key: "V",
        shiftKey: true,
      })
    );
    const data = new DataTransfer();
    data.setData("text/plain", "held");
    canvas.dispatchEvent(
      new ClipboardEvent("paste", { cancelable: true, clipboardData: data })
    );
    expect(sent(socket)).toStrictEqual([
      key("key_down", "ShiftLeft", 0xff_e1),
      clip("held"),
      key("key_down", "ControlLeft", 0xff_e3),
      key("key_down", "KeyV", 0x56),
      key("key_up", "KeyV", 0x56),
      key("key_up", "ControlLeft", 0xff_e3),
    ]);
  });

  it("keeps a Control the person holds down when it pastes", () => {
    const { canvas, socket } = seatOnPage("human");
    canvas.dispatchEvent(
      new KeyboardEvent("keydown", {
        code: "ControlLeft",
        ctrlKey: true,
        key: "Control",
      })
    );
    const data = new DataTransfer();
    data.setData("text/plain", "held");
    canvas.dispatchEvent(
      new ClipboardEvent("paste", { cancelable: true, clipboardData: data })
    );
    expect(sent(socket)).toStrictEqual([
      key("key_down", "ControlLeft", 0xff_e3),
      {
        data: new TextEncoder().encode("held"),
        mime: "text/plain;charset=utf-8",
        type: "clipboard",
      },
      key("key_down", "KeyV", 0x76),
      key("key_up", "KeyV", 0x76),
    ]);
  });

  it("pastes nothing on the next Seat the viewer connects to", async () => {
    vi.stubGlobal("navigator", { clipboard, platform: "MacIntel" });
    clipboard.read.mockRejectedValue(new Error("denied"));
    const text = Promise.withResolvers<string>();
    clipboard.readText.mockReturnValue(text.promise);
    const first = seatOnPage("human");
    first.canvas.dispatchEvent(
      new KeyboardEvent("keydown", { code: "KeyV", ctrlKey: true, key: "v" })
    );
    await vi.waitFor(() => {
      expect(clipboard.readText).toHaveBeenCalledWith();
    });
    const next = seatOnPage("human", first.viewer);
    next.socket.sent.length = 0;

    text.resolve("for the first Seat");
    await settle();
    expect(sentFrames(next.socket)).toStrictEqual([]);
  });

  it("puts bytes on the Seat's clipboard as their type", () => {
    const { viewer, socket } = seatOnPage("human");
    viewer.sendClipboard(PNG_BYTES, "image/png");
    expect(sent(socket)).toStrictEqual([
      { data: PNG_BYTES, mime: "image/png", type: "clipboard" },
    ]);
  });
});
