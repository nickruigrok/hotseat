/** A stand-in for the browser's `WebSocket`, driven by the test. */
export class FakeSocket extends EventTarget {
  static readonly opened: FakeSocket[] = [];
  /** Whether new sockets fail to connect. */
  static refuse = false;

  readonly url: string;
  readonly protocols: string[];
  closed = false;

  constructor(url: string, protocols: string[]) {
    super();
    this.url = url;
    this.protocols = protocols;
    FakeSocket.opened.push(this);
    // A real socket connects after the constructor returns.
    queueMicrotask(() => {
      this.dispatchEvent(new Event(FakeSocket.refuse ? "error" : "open"));
    });
  }

  /** The host sends a text message. */
  receive(text: string): void {
    this.dispatchEvent(new MessageEvent("message", { data: text }));
  }

  /** The host closes the connection. */
  hangUp(code: number, reason: string): void {
    this.dispatchEvent(new CloseEvent("close", { code, reason }));
  }

  close(): void {
    this.closed = true;
  }
}
