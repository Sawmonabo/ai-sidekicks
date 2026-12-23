import type { Clock, ScheduledHandle } from "#renderer/lib/clock.js";
import type { WorkerPort } from "#renderer/lib/worker-port.js";
import type { StretchRequest } from "./processor.js";
import { CALL_RATE, FRAMES_PER_SECOND, SPEECH_OUTPUT } from "../capture/frames.js";
import outputUrl from "./output.ts?worker&url";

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
  readonly #failed: () => void;
  #worker: WorkerPort<StretchRequest, never> | undefined;
  #control: MessagePort | undefined;
  #source: MessagePort | undefined;
  #node: AudioWorkletNode | undefined;
  #closed = false;
  readonly #clock: Clock;
  #deadline: ScheduledHandle | undefined;

  constructor(context: AudioContext, clock: Clock, failed: () => void) {
    this.#clock = clock;
    this.#failed = () => {
      if (!this.#closed) failed();
    };
    // A processor that fails before reporting ready cannot reject its pending setup promise.
    this.#deadline = clock.scheduleTimeout(failed, 5_000);
    this.#ready = this.#prepare(context, failed)
      .catch(() => {
        if (!this.#closed) failed();
        return undefined;
      })
      .finally(() => this.#clearDeadline());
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
      void node.dropBuffers(time - 0.5).catch(this.#failed);
      while (next < request.duration && next < time + 1) {
        const samples = request.second(next++);
        void node.addBuffers([samples], [samples.buffer]).catch(this.#failed);
      }
    };
    feed(0);
    await node.setUpdateInterval(1 / 3, feed);
    if (this.#closed) return;
    await node.start(undefined, 0, undefined, PLAYBACK_RATE);
    if (this.#closed || !this.#source || !this.#node) return;
    this.#node.connect(output);
    this.#node.port.postMessage(this.#source, [this.#source]);
    this.#source = undefined;
  }

  dispose(): void {
    this.#clearDeadline();
    this.#closed = true;
    this.#control?.close();
    this.#source?.close();
    if (this.#worker) {
      this.#worker.onerror = null;
      this.#worker.onmessageerror = null;
      this.#worker.terminate();
      this.#worker = undefined;
    }
    if (this.#node) {
      this.#node.onprocessorerror = null;
      this.#node.port.postMessage(null);
      this.#node.disconnect();
      this.#node.port.close();
      this.#node = undefined;
    }
  }

  #clearDeadline(): void {
    if (this.#deadline !== undefined) this.#clock.cancel(this.#deadline);
    this.#deadline = undefined;
  }

  async #prepare(context: AudioContext, failed: () => void): Promise<Stretch | undefined> {
    const [{ default: createNode }] = await Promise.all([
      import("signalsmith-stretch"),
      context.audioWorklet.addModule(outputUrl),
    ]);
    if (this.#closed) return undefined;
    const node = new AudioWorkletNode(context, SPEECH_OUTPUT, {
      numberOfInputs: 0,
      numberOfOutputs: 1,
      outputChannelCount: [1],
    });
    this.#node = node;
    node.onprocessorerror = failed;
    const worker: WorkerPort<StretchRequest, never> = new Worker(
      new URL("./processor.ts", import.meta.url),
      { type: "module", name: "stretch" },
    );
    this.#worker = worker;
    worker.onerror = failed;
    worker.onmessageerror = failed;
    const output = new MessageChannel();
    const control = new MessageChannel();
    this.#source = output.port1;
    this.#control = control.port1;
    worker.postMessage({ control: control.port2, output: output.port2 }, [
      control.port2,
      output.port2,
    ]);
    return createNode(undefined, { controlPort: control.port1 });
  }
}

type Stretch = Awaited<ReturnType<typeof import("signalsmith-stretch").default>>;
