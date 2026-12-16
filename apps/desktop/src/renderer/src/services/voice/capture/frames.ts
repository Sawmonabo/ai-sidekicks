/** Samples per second on the call track. Held requests keep every other sample. */
export const CALL_RATE = 48_000;
/** Dictation's wire sampling rate. */
export const DICTATION_RATE = 16_000;
/** One meter reading and one capture packet per interval. */
export const FRAMES_PER_SECOND = 20;
/** Maximum duration of a recording and of one held request. */
export const RECORDING_SECONDS = 120;
/** The processor that plays a held request into the call. */
export const SPEECH_OUTPUT = "speech-output";

/** The processor the microphone feeds in this audio context. */
export const CAPTURE_PROCESSOR = "microphone";

/** What the microphone is feeding. Tap audio stays in the worklet. */
export type CaptureTarget = "dictation" | "hold" | "tap";
/** A level reading with captured samples, or the last word after all audio has gone out. */
export type CaptureMessage =
  | { kind: "audio"; level: number; samples?: Int16Array<ArrayBuffer> }
  | { kind: "finished" | "overflow" | "limit" | "noSound" };
