import {
  CAPTURE_PROCESSOR,
  FRAMES_PER_SECOND,
  RECORDING_SECONDS,
  type CaptureMessage,
  type CaptureTarget,
} from "./frames.js";

// These globals are supplied by the audio thread alone.
declare const sampleRate: number;
declare class AudioWorkletProcessor {
  readonly port: MessagePort;
}
declare function registerProcessor(name: string, processor: typeof MicrophoneProcessor): void;

const FRAME_SIZE = sampleRate / FRAMES_PER_SECOND;

class MicrophoneProcessor extends AudioWorkletProcessor {
  readonly #target: CaptureTarget;
  #input = new Float32Array(FRAME_SIZE);
  #used = 0;
  #energy = 0;
  #elapsed = 0;
  #heardSound = false;
  #closed = false;
  #ready = false;
  readonly #waiting: Float32Array[] = [];
  #position = 0;

  constructor(options: { processorOptions: { target: CaptureTarget } }) {
    super();
    this.#target = options.processorOptions.target;
    this.port.onmessage = (event: MessageEvent<"stop" | "connected" | "dispose">) => {
      if (event.data === "connected") this.#ready = true;
      else if (event.data === "stop") this.#stop();
      else {
        // An abandoned hold or an interrupted tap must not stay alive on the shared call context.
        this.#closed = true;
        this.#waiting.length = 0;
        this.port.close();
      }
    };
  }

  process(inputs: Float32Array[][], outputs: Float32Array[][]): boolean {
    const input = inputs[0]?.[0];
    if (!this.#closed && input) {
      for (const sample of input) {
        this.#input[this.#used++] = sample;
        this.#energy += sample * sample;
        if (this.#used === FRAME_SIZE) this.#flush();
        if (this.#closed) break;
      }
    }
    const output = outputs[0]?.[0];
    if (output && this.#ready) {
      for (let index = 0; index < output.length; index++) {
        const frame = this.#waiting[0];
        if (!frame) break;
        output[index] = frame[this.#position++] ?? 0;
        if (this.#position === FRAME_SIZE) {
          this.#waiting.shift();
          this.#position = 0;
          if (this.#closed && this.#waiting.length === 0) this.#post({ kind: "finished" });
        }
      }
    }
    return !this.#closed || this.#waiting.length !== 0;
  }

  #post(message: CaptureMessage): void {
    this.port.postMessage(
      message,
      message.kind === "audio" && message.samples ? [message.samples.buffer] : [],
    );
  }

  #stop(): void {
    if (this.#closed) return;
    this.#closed = true;
    if (this.#used > 0) this.#flush();
    if (this.#waiting.length === 0) this.#post({ kind: "finished" });
  }

  #flush(): void {
    const decibels = 10 * Math.log10(this.#energy / this.#used);
    const normalized = Math.min(1, Math.max(0, (decibels + 70) / 60));
    const level = Math.min(1, 1.4 * (Math.max(0, normalized - 0.2) / 0.8) ** 0.7);
    this.#elapsed += this.#used;
    this.#heardSound ||= this.#energy > 0;
    if (this.#target === "tap") {
      // The peer hears the oldest frame first. Skip quiet intervals only while catching up.
      if (this.#closed || level !== 0 || !this.#ready || this.#waiting.length <= 1) {
        if (this.#waiting.length >= FRAMES_PER_SECOND * RECORDING_SECONDS) {
          this.#post({ kind: "overflow" });
          this.#closed = true;
          this.#waiting.length = 0;
        } else {
          if (this.#used < FRAME_SIZE) this.#input.fill(0, this.#used);
          this.#waiting.push(this.#input);
          this.#input = new Float32Array(FRAME_SIZE);
        }
      }
      this.#post({ kind: "audio", level });
    } else {
      const step = this.#target === "hold" ? 2 : 1;
      const samples = new Int16Array(Math.ceil(this.#used / step));
      for (let index = 0; index < samples.length; index++) {
        const value = this.#input[index * step] ?? 0;
        samples[index] = Math.max(-32768, Math.min(32767, Math.round(value * 32768)));
      }
      this.#post({ kind: "audio", level, samples });
    }
    this.#used = 0;
    this.#energy = 0;
    if (!this.#closed && !this.#heardSound && this.#elapsed > 2 * sampleRate) {
      this.#post({ kind: "noSound" });
      this.#stop();
    } else if (
      !this.#closed &&
      this.#target !== "tap" &&
      this.#elapsed >= RECORDING_SECONDS * sampleRate
    ) {
      this.#post({ kind: "limit" });
      this.#stop();
    }
  }
}
registerProcessor(CAPTURE_PROCESSOR, MicrophoneProcessor);
