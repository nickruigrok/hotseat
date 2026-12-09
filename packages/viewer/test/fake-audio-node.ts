/** A Web Audio `AudioWorkletNode`. */
export class FakeAudioWorkletNode {
  static readonly made: FakeAudioWorkletNode[] = [];

  readonly processor: string;
  readonly options: unknown;
  readonly messages: unknown[] = [];
  /** What the node plays into, while connected. */
  output: unknown = null;
  readonly port = {
    postMessage: (message: unknown): void => {
      this.messages.push(message);
    },
  };

  constructor(_context: unknown, processor: string, options: unknown) {
    this.processor = processor;
    this.options = options;
    FakeAudioWorkletNode.made.push(this);
  }

  connect(destination: unknown): void {
    this.output = destination;
  }

  disconnect(): void {
    this.output = null;
  }
}
