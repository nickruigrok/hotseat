/**
 * A stand-in for the browser's WebSocket, the viewer's one outside system:
 * records what the viewer sends and lets a test play the host.
 */
export class FakeSocket extends EventTarget {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;
  static readonly opened: FakeSocket[] = [];

  readonly url: string;
  readonly protocols: string[];
  readonly sent: Uint8Array[] = [];
  binaryType = "blob";
  readyState = FakeSocket.CONNECTING;

  constructor(url: string, protocols: string[]) {
    super();
    this.url = url;
    this.protocols = protocols;
    FakeSocket.opened.push(this);
  }

  /** The host accepts the connection. */
  open(): void {
    this.readyState = FakeSocket.OPEN;
    this.dispatchEvent(new Event("open"));
  }

  /** The host sends a frame. */
  receive(bytes: Uint8Array): void {
    this.dispatchEvent(
      new MessageEvent("message", { data: new Uint8Array(bytes).buffer })
    );
  }

  send(bytes: Uint8Array): void {
    this.sent.push(bytes);
  }

  /** Closes the connection, from either end, with `reason`. */
  close(code = 1000, reason = ""): void {
    this.readyState = FakeSocket.CLOSED;
    this.dispatchEvent(new CloseEvent("close", { code, reason }));
  }
}

/** The socket the viewer opened last. */
export const lastSocket = (): FakeSocket => {
  const socket = FakeSocket.opened.at(-1);
  if (!socket) {
    throw new Error("the viewer opened no socket");
  }
  return socket;
};
