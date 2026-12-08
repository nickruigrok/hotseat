const utf8 = new TextDecoder("utf-8", { fatal: true });

/** Clipboard contents as text, for a `text/*` type in UTF-8. */
const textOf = (mime: string, data: Uint8Array): string | null => {
  if (!mime.toLowerCase().startsWith("text/")) {
    return null;
  }
  try {
    return utf8.decode(data);
  } catch {
    return null;
  }
};

/** The `clipboard` event: the Seat's clipboard changed. */
export class SeatClipboardEvent extends Event {
  readonly mime: string;
  readonly data: Uint8Array;
  /** The contents as text, for a `text/*` type in UTF-8; otherwise `null`. */
  readonly text: string | null;

  constructor(mime: string, data: Uint8Array) {
    super("clipboard");
    this.mime = mime;
    this.data = data;
    this.text = textOf(mime, data);
  }
}
