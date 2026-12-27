import type { VoiceMode } from "@ai-sidekicks/contracts/machine/settings";
import {
  CALL_RATE,
  FRAMES_PER_SECOND,
  RECORDING_SECONDS,
  type CaptureMessage,
} from "../capture/frames.js";
import { Microphone } from "../capture/microphone.js";
import { captureFailure, type RecordingTarget, type VoiceFailure } from "../recording.js";
import { CallPeer } from "./peer.js";
import { HeldSpeech, Playback } from "./playback.js";

/** A live conversation outlives the composer. The microphone belongs to one press at a time. */
export class Conversation {
  readonly #target: RecordingTarget;
  readonly #context = new AudioContext({ sampleRate: CALL_RATE });
  readonly #output: MediaStreamAudioDestinationNode;
  readonly #queue: Request[];
  readonly #onConnected: () => void;
  readonly #ended: (failure: VoiceFailure | undefined, held: HeldSpeech[]) => void;
  #peer: CallPeer | undefined;
  #connected = false;
  #playing = false;
  #microphone: Microphone | undefined;
  #mode: VoiceMode | undefined;
  #hold: Request | undefined;
  #disposed = false;

  constructor(
    target: RecordingTarget,
    held: HeldSpeech[],
    onConnected: () => void,
    ended: (failure: VoiceFailure | undefined, held: HeldSpeech[]) => void,
  ) {
    try {
      this.#output = this.#context.createMediaStreamDestination();
    } catch (error) {
      void this.#context.close();
      throw error;
    }
    this.#target = target;
    this.#onConnected = onConnected;
    this.#queue = held.map((speech) => ({ speech }));
    this.#ended = ended;
  }

  connect(): void {
    if (this.#peer || this.#disposed) return;
    try {
      this.#peer = new CallPeer(this.#target, this.#output, {
        connected: () => {
          this.#connected = true;
          this.#onConnected();
          this.#playNext();
        },
        ended: (failure) => this.#finish(failure),
      });
    } catch {
      this.#drop();
      return;
    }
    void this.#context
      .resume()
      .then(() => this.#peer?.connect())
      .catch(() => this.#drop());
  }

  silence(): void {
    this.#peer?.silence();
  }

  async begin(mode: VoiceMode, isCurrent: () => boolean): Promise<void> {
    if (this.#microphone || this.#disposed) return;
    this.#mode = mode;
    if (mode === "hold") {
      // A stalled peer may retain one playing request and up to one full recording waiting.
      const waiting = this.#queue.reduce(
        (frames, { speech }, index) =>
          this.#playing && index === 0
            ? frames
            : frames + Math.ceil(speech.duration * FRAMES_PER_SECOND),
        0,
      );
      if (waiting >= RECORDING_SECONDS * FRAMES_PER_SECOND) {
        this.#drop();
        return;
      }
      this.#hold = { speech: new HeldSpeech() };
      if (this.#queue.length === 0)
        this.#hold.playback = new Playback(this.#context, this.#target.clock, () => this.#drop());
    }
    const microphone = new Microphone(this.#context, (frame) => {
      if (this.#microphone !== microphone) return;
      // Focus or the active binding can change while the worklet drains a release.
      if (frame.kind === "finished" && !isCurrent()) this.cancel();
      else this.#record(frame);
    });
    this.#microphone = microphone;
    try {
      await microphone.open(mode, this.#output);
    } catch (error) {
      if (this.#microphone === microphone) {
        const failure = captureFailure(error);
        if (!this.#peer) this.#finish(failure);
        else {
          this.#clearCapture();
          this.#target.onFailure(failure);
        }
      }
      return;
    }
    if (this.#microphone !== microphone) return;
    this.#target.onListening(mode);
    this.connect();
    this.#playNext();
  }

  stop(): void {
    if (this.#mode === "tap") this.cancel();
    else this.#microphone?.stop();
  }

  cancel(): void {
    // Muting a tap disconnects its worklet immediately, including any backlog before the
    // peer became ready. An abandoned hold must never join the release queue.
    if (!this.#peer) this.#finish();
    else this.#clearCapture();
  }

  dispose(): Promise<boolean> | undefined {
    if (this.#disposed) return undefined;
    this.#disposed = true;
    this.#clearCapture();
    const stopped = this.#peer?.dispose();
    for (const { playback } of this.#queue) playback?.dispose();
    this.#queue.length = 0;
    for (const track of this.#output.stream.getTracks()) track.stop();
    void this.#context.close();
    return stopped;
  }

  #record(frame: CaptureMessage): void {
    switch (frame.kind) {
      case "audio":
        this.#target.onLevel(frame.level);
        if (frame.samples) this.#hold?.speech.add(frame.samples, frame.level);
        break;
      case "limit":
        this.stop();
        break;
      case "noSound":
        if (!this.#peer) this.#finish({ reason: "noSound" });
        else {
          this.#clearCapture();
          this.#target.onFailure({ reason: "noSound" });
        }
        break;
      case "overflow":
        this.#drop();
        break;
      case "finished": {
        const hold = this.#hold;
        if (hold?.speech.heard) {
          this.#queue.push(hold);
          this.#hold = undefined;
        } else if (hold) {
          this.#target.onFailure({ reason: "noSpeech" });
        }
        if (!this.#peer && this.#queue.length === 0) this.#finish();
        else {
          this.#clearCapture();
          this.#playNext();
        }
        break;
      }
    }
  }

  #playNext(): void {
    if (!this.#connected || this.#disposed || this.#playing) return;
    const next = this.#queue[0];
    if (!next) {
      if (this.#mode === "tap") this.#microphone?.ready();
      return;
    }
    this.#playing = true;
    const playback = (next.playback ??= new Playback(this.#context, this.#target.clock, () =>
      this.#drop(),
    ));
    void playback
      .play(next.speech, this.#output, () => {
        this.#queue.shift();
        this.#playing = false;
        this.#playNext();
      })
      .catch(() => this.#drop());
  }

  #clearCapture(): void {
    this.#microphone?.dispose();
    this.#microphone = undefined;
    this.#mode = undefined;
    this.#hold?.playback?.dispose();
    this.#hold = undefined;
    this.#target.onListening(undefined);
  }

  #drop(): void {
    this.#finish({ reason: "notSent" });
  }

  #finish(failure?: VoiceFailure): void {
    if (this.#disposed) return;
    // Only a released hold can be retried. Never replay a request that may already
    // have reached the peer, or one the person was still holding.
    const held = this.#queue.slice(this.#playing ? 1 : 0).map((request) => request.speech);
    void this.dispose();
    this.#ended(
      failure?.reason === "notSent"
        ? { reason: "callFailed", wasConnected: this.#connected }
        : failure,
      held,
    );
  }
}

interface Request {
  readonly speech: HeldSpeech;
  playback?: Playback;
}
