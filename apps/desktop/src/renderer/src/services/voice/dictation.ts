import type { VoiceMode } from "@ai-sidekicks/contracts/machine/settings";
import {
  VOICE_DICTATION_FRAME_MAX_BYTES,
  type VoiceDictationFrame,
} from "@ai-sidekicks/contracts/voice";
import { VOICE_DICTATION_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { ScheduledHandle } from "#renderer/lib/clock.js";
import { callDaemon } from "../daemon/reply.js";
import { openObservedSubscription } from "../transport/observed-subscription.js";
import {
  DICTATION_RATE,
  FRAMES_PER_SECOND,
  RECORDING_SECONDS,
  type CaptureMessage,
} from "./capture/frames.js";
import { Microphone } from "./capture/microphone.js";
import {
  captureFailure,
  startFailure,
  type RecordingTarget,
  type VoiceFailure,
} from "./recording.js";

/** One dictation socket. Only its final words can reach the saved draft. */
export class Dictation {
  readonly #operationId = crypto.randomUUID();
  readonly #target: RecordingTarget;
  readonly #finished: (words: string | undefined) => void;
  readonly #context = new AudioContext({ sampleRate: DICTATION_RATE });
  readonly #microphone = new Microphone(this.#context, (frame) => this.#record(frame));
  #release: Unsubscribe | undefined;
  #reconnectDeadline: ScheduledHandle | undefined;
  #immediateRetryAt: number | undefined;
  #started = false;
  #ended = false;
  #stopping = false;
  #drained = false;
  #sentStop = false;
  #ready = false;
  #writing = false;
  #next = 0;
  #words = "";
  #quietFrames = 0;
  #buffer = new Uint8Array(VOICE_DICTATION_FRAME_MAX_BYTES);
  #used = 0;
  readonly #queue: Uint8Array[] = [];
  readonly #recorded: Uint8Array[] = [];
  constructor(target: RecordingTarget, finished: (words: string | undefined) => void) {
    this.#target = target;
    this.#finished = finished;
  }

  get recorded(): readonly Uint8Array[] {
    return this.#recorded;
  }

  async begin(mode: VoiceMode, previous?: readonly Uint8Array[]): Promise<void> {
    if (previous) {
      this.#queue.push(...previous);
      this.#recorded.push(...previous);
      this.#stopping = true;
      this.#drained = true;
      await this.#start();
      return;
    }
    try {
      await this.#microphone.open("dictation", this.#context.destination);
    } catch (error) {
      this.#end(captureFailure(error));
      return;
    }
    if (this.#ended || this.#stopping) return;
    this.#target.onListening(mode);
    await this.#start();
  }

  stop(): void {
    if (this.#stopping || this.#ended) return;
    this.#stopping = true;
    this.#microphone.stop();
  }

  cancel(): void {
    this.#end(undefined, true);
  }

  async #start(): Promise<void> {
    const { bridge, sessionId } = this.#target;
    const reply = await callDaemon(bridge, "voice.dictation.start", {
      binding: this.#target.binding,
      sessionId,
      operationId: this.#operationId,
    });
    if (reply.status === "refused") {
      this.#end(startFailure(reply.refusal.code, "dictation"));
      return;
    }
    if (this.#ended) {
      await this.#stopService(true);
      return;
    }
    this.#started = true;
    this.#listen();
  }

  #listen(): void {
    const { bridge, clock } = this.#target;
    this.#release?.();
    this.#release = undefined;
    try {
      const release = openObservedSubscription(bridge.transportReconnect, () =>
        bridge.daemon.subscribe(
          VOICE_DICTATION_STREAM,
          { operationId: this.#operationId },
          (payload) => this.#receive(payload as VoiceDictationFrame),
          (end) => {
            if (end.reason === "failed" || end.reason === "unsendable") this.#reconnect();
            else this.#end({ reason: "notSent" });
          },
          () => {
            if (this.#ended) return;
            if (this.#reconnectDeadline !== undefined) clock.cancel(this.#reconnectDeadline);
            this.#reconnectDeadline = undefined;
            this.#ready = true;
            void this.#write();
          },
        ),
      );
      if (this.#ended || this.#release) release();
      else this.#release = release;
    } catch {
      this.#reconnect();
    }
  }

  #reconnect(): void {
    if (this.#ended) return;
    this.#ready = false;
    this.#sentStop = false;
    this.#release?.();
    const { bridge, clock } = this.#target;
    this.#reconnectDeadline ??= clock.scheduleTimeout(() => this.#end({ reason: "notSent" }), 3000);
    this.#release = bridge.transportReconnect.subscribe(() => {
      if (!this.#ended) this.#listen();
    });
    // The port can already have reconnected by the time the failed write reaches us.
    if (
      this.#immediateRetryAt !== this.#next &&
      bridge.transportReconnect.reachability === "reachable"
    ) {
      this.#immediateRetryAt = this.#next;
      const waiting = this.#release;
      queueMicrotask(() => {
        if (!this.#ended && this.#release === waiting) this.#listen();
      });
    }
  }

  #receive(frame: VoiceDictationFrame): void {
    if (frame.sessionId !== this.#target.sessionId || this.#ended) return;
    if (frame.kind === "words") {
      const words = [frame.committed, frame.inProgress].filter(Boolean).join(" ").trim();
      if (words !== this.#words) this.#quietFrames = 0;
      this.#words = words;
      this.#target.onWords(frame.committed, frame.inProgress);
    } else {
      this.#started = false;
      this.#end(frame.failure ?? (this.#words === "" ? { reason: "noSpeech" } : undefined));
    }
  }

  #record(message: CaptureMessage): void {
    if (this.#ended) return;
    switch (message.kind) {
      case "audio": {
        this.#target.onLevel(message.level);
        if (message.samples) {
          const audio = new Uint8Array(message.samples.buffer);
          this.#buffer.set(audio, this.#used);
          this.#used += audio.byteLength;
          if (this.#used === this.#buffer.byteLength) this.#enqueue();
        }
        if (++this.#quietFrames >= 15 * FRAMES_PER_SECOND) this.stop();
        break;
      }
      case "noSound":
        this.#end({ reason: "noSound" });
        break;
      case "overflow":
        this.#end({ reason: "notSent" });
        break;
      case "limit":
        this.stop();
        break;
      case "finished":
        this.#stopping = true;
        this.#drained = true;
        this.#target.onListening(undefined);
        if (this.#used !== 0) this.#enqueue();
        if (!this.#ready && this.#next === 0 && this.#queue.length === 0)
          this.#end({ reason: "noSpeech" });
        else void this.#write();
        break;
    }
  }

  #enqueue(): void {
    if (
      this.#queue.length >=
      (RECORDING_SECONDS * DICTATION_RATE * 2) / VOICE_DICTATION_FRAME_MAX_BYTES
    ) {
      this.#end({ reason: "notSent" });
      return;
    }
    const frame = this.#buffer.subarray(0, this.#used);
    this.#queue.push(frame);
    this.#recorded.push(frame);
    this.#buffer = new Uint8Array(VOICE_DICTATION_FRAME_MAX_BYTES);
    this.#used = 0;
    void this.#write();
  }

  async #write(): Promise<void> {
    if (this.#ended || this.#writing || !this.#ready || this.#sentStop) return;
    this.#writing = true;
    while (!this.#ended && this.#ready && this.#queue.length) {
      const audio = this.#queue.shift();
      if (!audio) break;
      const frame = { operationId: this.#operationId, audio, sequenceNumber: this.#next++ };
      const result = await callDaemon(this.#target.bridge, "voice.dictation.write", frame);
      if (result.status === "refused") {
        if (
          !this.#ready ||
          result.refusal.code === "call-rejected" ||
          this.#target.bridge.transportReconnect.reachability === "unreachable"
        ) {
          // A lost acknowledgment is safe to repeat with the same sequence number.
          this.#queue.unshift(audio);
          this.#next--;
          this.#writing = false;
          this.#reconnect();
          return;
        }
        this.#end(startFailure(result.refusal.code, "dictation"));
        return;
      }
    }
    this.#writing = false;
    if (!this.#ended && this.#ready && this.#drained) await this.#stopService(false);
  }

  async #stopService(cancel: boolean): Promise<void> {
    if (this.#sentStop && !cancel) return;
    this.#sentStop = true;
    const answer = await callDaemon(this.#target.bridge, "voice.dictation.stop", {
      operationId: this.#operationId,
      cancel,
    });
    if (answer.status === "refused" && this.#ready) {
      if (answer.refusal.code === "call-rejected") this.#reconnect();
      else this.#end({ reason: "notSent" });
    }
  }

  #end(failure?: VoiceFailure, canceled = false): void {
    if (this.#ended) return;
    this.#ended = true;
    this.#release?.();
    if (this.#reconnectDeadline !== undefined) this.#target.clock.cancel(this.#reconnectDeadline);
    this.#microphone.dispose();
    void this.#context.close();
    if (this.#started) void this.#stopService(true);
    if (failure?.reason === "notSent" && this.#used !== 0)
      this.#recorded.push(this.#buffer.subarray(0, this.#used));
    this.#target.onListening(undefined);
    if (failure) this.#target.onFailure(failure);
    this.#finished(canceled || failure ? undefined : this.#words);
  }
}
