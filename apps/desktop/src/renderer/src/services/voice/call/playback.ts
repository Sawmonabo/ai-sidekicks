import { CALL_RATE, FRAMES_PER_SECOND } from "../capture/frames.js";
import processorUrl from "./processor.ts?worker&url";

const STORED_RATE = CALL_RATE / 2;
const PLAYBACK_RATE = 1.5;
const PAUSE_FRAMES = FRAMES_PER_SECOND / 5;

/** The only full copy of a request. A retry starts at its first sample. */
export class HeldSpeech {
  readonly #frames: Int16Array[] = [];
  #samples = 0;
  #quiet = 0;
  #heard = false;

  get heard(): boolean {
    return this.#heard;
  }
  get duration(): number {
    return this.#samples / STORED_RATE;
  }

  add(frame: Int16Array, level: number): void {
    if (level === 0) {
      if (++this.#quiet > PAUSE_FRAMES) return;
    } else {
      this.#quiet = 0;
      this.#heard = true;
    }
    this.#samples += frame.length;
    this.#frames.push(frame);
  }

  // The next piece's first sample also supplies the last midpoint of this one.
  second(index: number): Float32Array<ArrayBuffer> {
    const length = Math.min(STORED_RATE, this.#samples - index * STORED_RATE);
    const samples = new Float32Array(length * 2);
    let offset = 0;
    for (let frameIndex = index * FRAMES_PER_SECOND; offset < samples.length; frameIndex++) {
      const frame = this.#frames[frameIndex];
      if (!frame) break;
      for (let position = 0; position < frame.length; position++) {
        const sample = frame[position] ?? 0;
        const next = frame[position + 1] ?? this.#frames[frameIndex + 1]?.[0] ?? sample;
        samples[offset++] = sample / 32768;
        samples[offset++] = (sample + next) / 65536;
      }
    }
    return samples;
  }
}

/** Warm the processor while Space is held. A release feeds one second at a time. */
export class Playback {
  readonly #ready: Promise<Stretch | undefined>;
  #node: Stretch | undefined;
  #closed = false;

  constructor(context: AudioContext, failed: () => void) {
    this.#ready = this.#prepare(context, failed).catch(() => {
      if (!this.#closed) failed();
      return undefined;
    });
  }

  async play(request: HeldSpeech, output: AudioNode, done: () => void): Promise<void> {
    const node = await this.#ready;
    if (!node || this.#closed) return;
    let next = 0;
    const feed = (time: number): void => {
      if (this.#closed) return;
      // Leave a tail for the processor's latency, including at the last piece.
      if (time >= request.duration + 0.5) {
        this.dispose();
        done();
        return;
      }
      void node.dropBuffers(time - 0.5);
      while (next < request.duration && next < time + 1) {
        const samples = request.second(next++);
        void node.addBuffers([samples], [samples.buffer]);
      }
    };
    node.connect(output);
    feed(0);
    await node.setUpdateInterval(1 / 3, feed);
    if (!this.#closed) await node.start(undefined, 0, undefined, PLAYBACK_RATE);
  }

  dispose(): void {
    this.#closed = true;
    if (this.#node) {
      this.#node.onprocessorerror = null;
      this.#node.disconnect();
      this.#node.port.close();
      this.#node = undefined;
    }
  }

  async #prepare(context: AudioContext, failed: () => void): Promise<Stretch | undefined> {
    const { default: createNode } = await import("signalsmith-stretch");
    if (this.#closed) return undefined;
    createNode.moduleUrl = processorUrl;
    const node = await createNode(context, {
      numberOfInputs: 0,
      numberOfOutputs: 1,
      outputChannelCount: [1],
    });
    this.#node = node;
    if (this.#closed) {
      this.dispose();
      return undefined;
    }
    node.onprocessorerror = failed;
    return node;
  }
}

type Stretch = Awaited<ReturnType<typeof import("signalsmith-stretch").default>>;
