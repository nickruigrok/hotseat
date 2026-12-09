/** A WebCodecs `EncodedVideoChunk` or `EncodedAudioChunk`. */
export class FakeChunk {
  readonly type: string;
  readonly timestamp: number;
  readonly data: Uint8Array;

  constructor({
    type,
    timestamp,
    data,
  }: {
    type: string;
    timestamp: number;
    data: Uint8Array;
  }) {
    this.type = type;
    this.timestamp = timestamp;
    this.data = data;
  }
}
