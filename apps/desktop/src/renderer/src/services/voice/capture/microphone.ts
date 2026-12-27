import moduleUrl from "./processor.ts?worker&url";
import { CAPTURE_PROCESSOR, type CaptureMessage, type CaptureTarget } from "./frames.js";

/** A microphone feeds one request. Only a deliberate recording finish drains the last frames. */
export class Microphone {
  readonly #context: AudioContext;
  readonly #receive: (frame: CaptureMessage) => void;
  #stream: MediaStream | undefined;
  #source: MediaStreamAudioSourceNode | undefined;
  #processor: AudioWorkletNode | undefined;
  #stopped = false;
  #connected = false;
  #disposed = false;

  constructor(context: AudioContext, receive: (frame: CaptureMessage) => void) {
    this.#context = context;
    this.#receive = receive;
  }

  async open(target: CaptureTarget, output: AudioNode): Promise<void> {
    const context = this.#context;
    const capture = navigator.mediaDevices
      .getUserMedia({
        audio: {
          channelCount: 1,
          echoCancellation: true,
          noiseSuppression: true,
          autoGainControl: true,
        },
        video: false,
      })
      .then((stream) => {
        if (this.#disposed || this.#stopped) {
          for (const track of stream.getTracks()) track.stop();
        } else {
          this.#stream = stream;
          for (const track of stream.getAudioTracks()) {
            track.onended = () => this.#receive({ kind: "noSound" });
            track.onmute = track.onended;
          }
        }
      });
    await Promise.all([capture, context.resume(), context.audioWorklet.addModule(moduleUrl)]);
    if (!this.#stream || this.#disposed || this.#stopped) return;
    const processor = new AudioWorkletNode(context, CAPTURE_PROCESSOR, {
      numberOfInputs: 1,
      numberOfOutputs: 1,
      outputChannelCount: [1],
      channelCount: 1,
      channelCountMode: "explicit",
      processorOptions: { target },
    });
    this.#processor = processor;
    processor.port.onmessage = (event: MessageEvent<CaptureMessage>) => this.#receive(event.data);
    processor.onprocessorerror = () => this.#receive({ kind: "overflow" });
    if (this.#connected) this.ready();
    this.#source = context.createMediaStreamSource(this.#stream);
    this.#source.connect(processor);
    processor.connect(output);
  }

  ready(): void {
    this.#connected = true;
    this.#processor?.port.postMessage("connected");
  }

  stop(): void {
    if (this.#stopped || this.#disposed) return;
    this.#stopped = true;
    if (this.#processor) this.#processor.port.postMessage("stop");
    else this.#receive({ kind: "finished" });
    this.#closeTracks();
  }

  dispose(): void {
    this.#disposed = true;
    this.#closeTracks();
    if (this.#processor) {
      const processor = this.#processor;
      this.#processor = undefined;
      processor.onprocessorerror = null;
      processor.port.onmessage = null;
      processor.port.postMessage("dispose");
      processor.disconnect();
      processor.port.close();
    }
  }

  #closeTracks(): void {
    this.#source?.disconnect();
    this.#source = undefined;
    for (const track of this.#stream?.getTracks() ?? []) {
      track.onended = null;
      track.onmute = null;
      track.stop();
    }
    this.#stream = undefined;
  }
}
