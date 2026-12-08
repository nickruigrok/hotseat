type Entries = { contentRect: { width: number; height: number } }[];

/** A `ResizeObserver` the test lays out. */
export class FakeResizeObserver {
  static readonly made: FakeResizeObserver[] = [];

  observed: Element | null = null;
  readonly #notify: (entries: Entries) => void;

  constructor(notify: (entries: Entries) => void) {
    this.#notify = notify;
    FakeResizeObserver.made.push(this);
  }

  observe(element: Element): void {
    this.observed = element;
  }

  disconnect(): void {
    this.observed = null;
  }

  /** The browser lays the observed element out at a new size. */
  resize(width: number, height: number): void {
    if (this.observed) {
      this.#notify([{ contentRect: { height, width } }]);
    }
  }
}
