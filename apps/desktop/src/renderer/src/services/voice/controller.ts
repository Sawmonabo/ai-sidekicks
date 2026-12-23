import type { VoiceMode } from "@ai-sidekicks/contracts/machine/settings";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { VoiceKind, VoiceState } from "@ai-sidekicks/contracts/voice";
import { VOICE_STATE_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { Clock } from "#renderer/lib/clock.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { KeyBoundHolder } from "#renderer/lib/key-bound-holder.js";
import { callDaemon } from "../daemon/reply.js";
import { machineSettingsHolder } from "../machine-settings/holder.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";
import { Conversation } from "./call/conversation.js";
import type { HeldSpeech } from "./call/playback.js";
import { Dictation } from "./dictation.js";
import {
  captureFailure,
  startFailure,
  type RecordingTarget,
  type VoiceFailure,
} from "./recording.js";

/** The draft at the first Space, before its ordinary edit can replace a selection. */
export interface SpokenInsertion {
  readonly text: string;
  readonly start: number;
  readonly end: number;
}

/** A press names its session and the particular draft to receive dictation at settlement. */
export interface SpeechPress {
  readonly sessionId: SessionId;
  readonly kind: VoiceKind;
  readonly mode: VoiceMode;
  readonly clock: Clock;
  readonly composer: string;
  readonly line: HTMLTextAreaElement;
  readonly binding: string;
  readonly insert: SpokenInsertion;
  readonly commit: (words: string | undefined, send: boolean) => void;
}

/** The line only shows a refusal in the session that made the request. */
export type VoiceNotice = VoiceFailure | { readonly reason: "notice"; readonly words: string };

/** Calls, settling words and the visible microphone belong to the active session alone. */
export interface VoiceReading {
  readonly sessionId: SessionId | null;
  readonly press: SpeechPress | undefined;
  readonly listening: VoiceMode | undefined;
  readonly committed: string;
  readonly interim: string;
  readonly notice: { sessionId: SessionId; value: VoiceNotice } | undefined;
}

const IDLE: VoiceReading = {
  sessionId: null,
  press: undefined,
  listening: undefined,
  committed: "",
  interim: "",
  notice: undefined,
};

/** One device's peer and recording, kept while the person looks at another conversation. */
export class VoiceController {
  readonly #bridge: PlatformBridge;
  readonly #listeners = new Emitter<void>("voice change");
  readonly #meter = new Emitter<void>("microphone level");
  readonly #calls = new Emitter<SessionId>("voice call end");
  #release: Unsubscribe | undefined;
  #reading = IDLE;
  #level = 0;
  #dictation: Dictation | undefined;
  #binding: string | undefined;
  #sendOnRelease = false;
  #call: Conversation | undefined;
  #retry: (() => void) | undefined;
  #commands = Promise.resolve();
  #stateFailure: string | undefined;
  #disposed = false;

  snapshot = (): VoiceReading => this.#reading;

  level = (): number => this.#level;
  subscribe = (notify: () => void): Unsubscribe => this.#listeners.subscribe(notify);
  subscribeLevel = (notify: () => void): Unsubscribe => this.#meter.subscribe(notify);
  subscribeCalls = (notify: (sessionId: SessionId) => void): Unsubscribe =>
    this.#calls.subscribe(notify);

  constructor(bridge: PlatformBridge) {
    this.#bridge = bridge;
  }

  start(): void {
    if (this.#release || this.#disposed) return;
    // A first-line command may arrive before a composer has subscribed to the device's state.
    this.#commands = new Promise<void>((resolve) => {
      this.#release = openReopeningSubscription({
        signal: this.#bridge.transportReconnect,
        subject: VOICE_STATE_STREAM,
        firstOpenFailure: "refuseAndRetry",
        open: (deliver, end) => this.#bridge.daemon.subscribe(VOICE_STATE_STREAM, {}, deliver, end),
        onFrame: (message) => {
          this.#stateFailure = undefined;
          this.#move((message as VoiceState).sessionId);
          resolve();
        },
        onReopenRefusal: (failure) => {
          if (!failure) return;
          this.#stateFailure = refusedActWords("check voice", failure);
          const sessionId = this.#reading.sessionId;
          if (sessionId) this.report(sessionId, { reason: "notice", words: this.#stateFailure });
          resolve();
        },
      });
    });
  }

  command(sessionId: SessionId, argument: string): boolean {
    if (argument !== "" && argument !== "off" && argument !== "hold" && argument !== "tap")
      return false;
    this.start();
    this.#commands = this.#commands.then(async () => {
      if (this.#disposed) return;
      if (this.#stateFailure && argument !== "off") {
        this.report(sessionId, { reason: "notice", words: this.#stateFailure });
        return;
      }
      this.dismiss(sessionId);
      const active = this.#reading.sessionId;
      if (argument === "off" && active === null && !this.#stateFailure) {
        this.report(sessionId, { reason: "notice", words: "Voice is already off" });
        return;
      }
      if (argument === "tap" || argument === "hold") {
        const store = machineSettingsHolder.acquire(this.#bridge);
        store.start();
        let voice = store.snapshot().reading?.settings.voice;
        if (!voice) {
          try {
            const reading = await this.#bridge.machineSettings.read();
            voice = (store.snapshot().reading ?? reading).settings.voice;
          } catch {
            this.report(sessionId, { reason: "notice", words: "Couldn't read voice settings" });
            return;
          }
        }
        if (this.#disposed) return;
        if (store.snapshot().pendingMembers.has("voice")) {
          this.report(sessionId, { reason: "notice", words: "Waiting for voice settings" });
          return;
        }
        if (voice.mode !== argument) {
          await store.choose("voice", { ...voice, mode: argument });
          if (this.#disposed) return;
          const failure = store.snapshot().refusalByMember.get("voice");
          if (failure) {
            this.report(sessionId, {
              reason: "notice",
              words: refusedActWords("save voice settings", failure),
            });
            return;
          }
        }
        if (this.#reading.sessionId === sessionId) return;
      }
      const off = argument === "off" || (argument === "" && active === sessionId);
      if (off) this.#move(null);
      const before = this.#reading.sessionId;
      const answer = await callDaemon(this.#bridge, "voice.state.update", {
        sessionId: off ? null : sessionId,
      });
      if (this.#disposed) return;
      if (answer.status === "served") {
        if (before === this.#reading.sessionId) this.#move(answer.value.sessionId);
      } else {
        if (off && this.#reading.sessionId === null) this.#move(active);
        const failure = startFailure(answer.refusal.code);
        this.report(
          sessionId,
          failure.reason === "notSent"
            ? {
                reason: "notice",
                words: refusedActWords(off ? "turn off voice" : "turn on voice", answer.refusal),
              }
            : failure,
        );
      }
    });
    return true;
  }

  report(sessionId: SessionId, value: VoiceNotice, retry?: () => void): void {
    this.#retry = retry;
    this.#publish({ notice: { sessionId, value } });
  }

  dismiss(sessionId: SessionId): void {
    if (this.#reading.notice?.sessionId === sessionId) {
      this.#retry = undefined;
      this.#publish({ notice: undefined });
    }
  }

  checkBinding(sessionId: SessionId, binding: string): void {
    if (this.#reading.sessionId !== sessionId || !this.#binding || binding === this.#binding)
      return;
    // A live peer and audio retained for retry must never cross an account change.
    this.#dictation?.cancel();
    this.#close();
    this.#publish({ ...IDLE, sessionId });
  }

  begin(press: SpeechPress, previous?: readonly Uint8Array[]): void {
    if (this.#disposed || this.#reading.sessionId !== press.sessionId || this.#reading.press)
      return;
    this.checkBinding(press.sessionId, press.binding);
    this.#binding = press.binding;
    this.dismiss(press.sessionId);
    this.#publish({ press });
    try {
      if (press.kind === "call") {
        void this.#conversation(press).begin(press.mode);
        return;
      }
      const target = this.#target(press, () => this.#dictation === recording);
      const recording: Dictation = new Dictation(
        {
          ...target,
          onFailure: (failure) => {
            if (this.#dictation !== recording) return;
            if (failure.reason !== "notSent") {
              target.onFailure(failure);
              return;
            }
            const frames = recording.recorded;
            this.report(press.sessionId, failure, () => {
              if (frames.length) this.begin(press, frames);
              else press.line.focus();
            });
          },
        },
        (words) => {
          const current = this.#dictation === recording;
          const send = current && this.#sendOnRelease;
          if (current) {
            this.#dictation = undefined;
            this.#publish({ press: undefined, committed: "", interim: "" });
          }
          press.commit(words, send);
        },
      );
      this.#sendOnRelease = previous !== undefined;
      this.#dictation = recording;
      void recording.begin(press.mode, previous);
    } catch (error) {
      this.#publish({ press: undefined });
      this.report(press.sessionId, captureFailure(error));
      press.commit(undefined, false);
    }
  }

  retry(sessionId: SessionId): void {
    if (this.#reading.notice?.sessionId !== sessionId) return;
    const retry = this.#retry;
    this.dismiss(sessionId);
    if (this.#reading.sessionId !== sessionId) return;
    try {
      retry?.();
    } catch (error) {
      this.report(sessionId, captureFailure(error));
    }
  }

  silence(sessionId: SessionId): void {
    if (sessionId === this.#reading.sessionId) this.#call?.silence();
  }

  stop(send = false): void {
    if (this.#dictation?.stop()) this.#sendOnRelease = send;
    this.#call?.stop();
  }

  cancel(): void {
    this.#dictation?.cancel();
    this.#call?.cancel();
  }

  dispose(): void {
    this.#disposed = true;
    this.#release?.();
    this.#release = undefined;
    this.#dictation?.cancel();
    this.#move(null);
  }

  #move(sessionId: SessionId | null): void {
    const prior = this.#reading.sessionId;
    if (prior === sessionId) return;
    this.#close();
    this.#publish({ ...IDLE, sessionId });
  }

  #close(): void {
    const prior = this.#reading.sessionId;
    const recording = this.#dictation;
    this.#dictation = undefined;
    recording?.stop();
    if (this.#call && prior) {
      const call = this.#call;
      this.#call = undefined;
      call.dispose();
      this.#calls.emit(prior);
    }
    this.#binding = undefined;
    this.#retry = undefined;
  }

  #publish(change: Partial<VoiceReading>): void {
    this.#reading = { ...this.#reading, ...change };
    this.#listeners.emit();
  }

  #target(
    { sessionId, clock, kind }: Pick<SpeechPress, "sessionId" | "clock" | "kind">,
    current: () => boolean,
  ): RecordingTarget {
    return {
      bridge: this.#bridge,
      sessionId,
      clock,
      onLevel: (level) => {
        if (!current() || this.#level === level) return;
        this.#level = level;
        this.#meter.emit();
      },
      onListening: (listening) => {
        if (!current()) return;
        this.#publish({
          listening,
          ...(listening === undefined && kind === "call" ? { press: undefined } : {}),
        });
      },
      onWords: (committed, interim) => {
        if (current()) this.#publish({ committed, interim });
      },
      onFailure: (failure) => {
        if (current()) this.report(sessionId, failure);
      },
    };
  }

  #conversation(
    { sessionId, clock, kind }: Pick<SpeechPress, "sessionId" | "clock" | "kind">,
    held: HeldSpeech[] = [],
  ): Conversation {
    if (this.#call) return this.#call;
    const press = { sessionId, clock, kind };
    const target = this.#target(press, () => this.#call === call);
    const call: Conversation = new Conversation(target, held, (failure, requests) => {
      if (this.#call !== call) return;
      this.#call = undefined;
      this.#calls.emit(press.sessionId);
      this.#publish({ interim: "", press: undefined, listening: undefined });
      if (failure?.reason === "notSent") {
        this.report(press.sessionId, failure, () => this.#conversation(press, requests).connect());
      } else if (failure) this.report(press.sessionId, failure);
    });
    this.#call = call;
    return call;
  }
}

/** The one voice owner shared by the session, composer and inspector on this bridge. */
export const voices: KeyBoundHolder<PlatformBridge, VoiceController> = new KeyBoundHolder(
  (bridge) => new VoiceController(bridge),
);
