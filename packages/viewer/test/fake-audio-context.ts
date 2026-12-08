/** A Web Audio `AudioContext`. */
export class FakeAudioContext {
  static readonly made: FakeAudioContext[] = [];
  /** The page's policy refuses the worklet's module, as a strict CSP does. */
  static refuseWorklet = false;

  readonly options: unknown;
  readonly destination = { name: "speakers" };
  readonly modules: string[] = [];
  state = "suspended";
  readonly audioWorklet = {
    addModule: async (url: string): Promise<void> => {
      this.modules.push(url);
      await Promise.resolve();
      if (FakeAudioContext.refuseWorklet) {
        throw new DOMException("refused by the page's policy", "AbortError");
      }
    },
  };

  constructor(options: unknown) {
    this.options = options;
    FakeAudioContext.made.push(this);
  }

  async resume(): Promise<void> {
    this.state = "running";
    await Promise.resolve();
  }

  async suspend(): Promise<void> {
    this.state = "suspended";
    await Promise.resolve();
  }

  async close(): Promise<void> {
    this.state = "closed";
    await Promise.resolve();
  }
}
