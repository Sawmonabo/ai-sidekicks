import { SPEECH_OUTPUT } from "../capture/frames.js";

// Two packets keep a worker's round trip off the sound path. The worker refills each in turn.
declare class AudioWorkletProcessor {
  readonly port: MessagePort;
}
declare function registerProcessor(name: string, processor: typeof SpeechOutput): void;

class SpeechOutput extends AudioWorkletProcessor {
  readonly #packets: Float32Array<ArrayBuffer>[] = [];
  #offset = 0;
  #source: MessagePort | undefined;
  #closed = false;

  constructor() {
    super();
    this.port.onmessage = ({ data }: MessageEvent<MessagePort | null>) => {
      if (!data) {
        this.#source?.close();
        this.#closed = true;
        return;
      }
      this.#source = data;
      data.onmessage = ({ data: packet }: MessageEvent<Float32Array<ArrayBuffer>>) => {
        this.#packets.push(packet);
      };
      this.#refill(new Float32Array(2048));
      this.#refill(new Float32Array(2048));
    };
  }
  process(_inputs: Float32Array[][], outputs: Float32Array[][]): boolean {
    const out = outputs[0]?.[0];
    if (out) {
      for (let index = 0; index < out.length; index++) {
        const next = this.#packets[0];
        if (!next) break;
        out[index] = next[this.#offset++] ?? 0;
        if (this.#offset === next.length) {
          this.#offset = 0;
          this.#packets.shift();
          this.#refill(next);
        }
      }
    }
    return !this.#closed;
  }
  #refill(packet: Float32Array<ArrayBuffer>): void {
    this.#source?.postMessage(packet, [packet.buffer]);
  }
}
registerProcessor(SPEECH_OUTPUT, SpeechOutput);
