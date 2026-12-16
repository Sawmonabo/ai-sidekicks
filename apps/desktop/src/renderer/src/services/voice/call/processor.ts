import { workerProcessor } from "signalsmith-stretch";
import { CALL_RATE } from "../capture/frames.js";

/** The control channel speaks the library's own protocol. The output channel serves audio. */
export interface StretchRequest {
  readonly control: MessagePort;
  readonly output: MessagePort;
}

// One worker per held request, paced by the audio thread even when the window is hidden.
globalThis.onmessage = ({ data: { control, output } }: MessageEvent<StretchRequest>) => {
  const render = workerProcessor(control, CALL_RATE);
  output.onmessage = ({ data }: MessageEvent<Float32Array<ArrayBuffer>>) => {
    for (let offset = 0; offset < data.length; offset += 128)
      render(data.subarray(offset, offset + 128));
    output.postMessage(data, [data.buffer]);
  };
};
