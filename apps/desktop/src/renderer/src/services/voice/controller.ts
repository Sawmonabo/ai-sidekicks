import type { VoiceMode } from "@ai-sidekicks/contracts/machine/settings";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { VoiceKind, VoiceState } from "@ai-sidekicks/contracts/voice";
import { VOICE_STATE_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { Clock } from "#renderer/lib/clock.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { KeyBoundHolder } from "#renderer/lib/key-bound-holder.js";
import { callDaemon } from "../daemon/reply.js";
import { machineSettingsHolder } from "../machine-settings/holder.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";
import { Conversation } from "./call/conversation.js";
import type { HeldSpeech } from "./call/playback.js";
import { Dictation } from "./dictation.js";
import { startFailure, type RecordingTarget, type VoiceFailure } from "./recording.js";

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
  readonly owner: Window;
  readonly insert: SpokenInsertion;
  readonly commit: (words: string | undefined) => void;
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
  readonly #listeners = new Set<() => void>();
  readonly #meter = new Set<() => void>();
  readonly #calls = new Set<(sessionId: SessionId) => void>();
  #release: Unsubscribe | undefined;
  #reading = IDLE;
  #level = 0;
  #dictation: Dictation | undefined;
  #call: Conversation | undefined;
  #retry: (() => void) | undefined;
  #commands = Promise.resolve();

  snapshot = (): VoiceReading => this.#reading;

  level = (): number => this.#level;
  subscribe = (notify: () => void): Unsubscribe => {
    this.#listeners.add(notify);
    return () => {
      this.#listeners.delete(notify);
    };
  };

  subscribeLevel = (notify: () => void): Unsubscribe => {
    this.#meter.add(notify);
    return () => {
      this.#meter.delete(notify);
    };
  };
  subscribeCalls = (notify: (sessionId: SessionId) => void): Unsubscribe => {
    this.#calls.add(notify);
    return () => {
      this.#calls.delete(notify);
    };
  };
  constructor(bridge: PlatformBridge) {
    this.#bridge = bridge;
  }

  start(): void {
    this.#release ??= openReopeningSubscription({
      signal: this.#bridge.transportReconnect,
      subject: VOICE_STATE_STREAM,
      firstOpenFailure: "refuseAndRetry",
      open: (deliver, end) => this.#bridge.daemon.subscribe(VOICE_STATE_STREAM, {}, deliver, end),
      onFrame: (message) => this.#move((message as VoiceState).sessionId),
      onReopenRefusal: (failure) => {
        const sessionId = this.#reading.sessionId;
        if (failure && sessionId)
          this.report(sessionId, {
            reason: "notice",
            words: refusedActWords("check voice", failure),
          });
      },
    });
  }

  command(sessionId: SessionId, argument: "" | "off" | VoiceMode): void {
    this.#commands = this.#commands.then(async () => {
      this.dismiss(sessionId);
      const active = this.#reading.sessionId;
      if (argument === "off" && active === null) {
        this.report(sessionId, { reason: "notice", words: "Voice is already off" });
        return;
      }
      if (argument === "tap" || argument === "hold") {
        const store = machineSettingsHolder.acquire(this.#bridge);
        const voice = store.snapshot().reading?.settings.voice;
        if (!voice || store.snapshot().pendingMembers.has("voice")) {
          this.report(sessionId, { reason: "notice", words: "Waiting for voice settings" });
          return;
        }
        if (voice.mode !== argument) {
          await store.choose("voice", { ...voice, mode: argument });
          const failure = store.snapshot().refusalByMember.get("voice");
          if (failure) {
            this.report(sessionId, {
              reason: "notice",
              words: refusedActWords("save voice settings", failure),
            });
            return;
          }
        }
        if (active === sessionId) return;
      }
      const off = argument === "off" || (argument === "" && active === sessionId);
      const answer = await callDaemon(this.#bridge, "voice.state.update", {
        sessionId: off ? null : sessionId,
      });
      if (answer.status === "served") this.#move(answer.value.sessionId);
      else {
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
  }

  report(sessionId: SessionId, value: VoiceNotice): void {
    this.#publish({ notice: { sessionId, value } });
  }

  dismiss(sessionId: SessionId): void {
    if (this.#reading.notice?.sessionId === sessionId) {
      this.#retry = undefined;
      this.#publish({ notice: undefined });
    }
  }

  begin(press: SpeechPress, previous?: readonly Uint8Array[]): void {
    if (this.#reading.sessionId !== press.sessionId || this.#reading.press) return;
    this.dismiss(press.sessionId);
    this.#publish({ press });
    if (press.kind === "call") {
      void this.#conversation(press).begin(press.mode);
      return;
    }
    const target = this.#target(press);
    const recording: Dictation = new Dictation(
      {
        ...target,
        onFailure: (failure) => {
          if (failure.reason === "notSent" && recording.recorded.length)
            this.#retry = () => this.begin(press, recording.recorded);
          target.onFailure(failure);
        },
      },
      (words) => {
        this.#dictation = undefined;
        this.#publish({ press: undefined, committed: "", interim: "" });
        press.commit(words);
      },
    );
    this.#dictation = recording;
    void recording.begin(press.mode, previous);
  }

  retry(sessionId: SessionId): void {
    const retry = this.#retry;
    this.dismiss(sessionId);
    if (this.#reading.sessionId === sessionId) retry?.();
  }

  silence(sessionId: SessionId): void {
    if (sessionId === this.#reading.sessionId) this.#call?.silence();
  }

  stop(): void {
    this.#dictation?.stop();
    this.#call?.stop();
  }

  cancel(): void {
    this.#dictation?.cancel();
    this.#call?.cancel();
  }

  dispose(): void {
    this.#release?.();
    this.#release = undefined;
    this.#move(null);
  }

  #move(sessionId: SessionId | null): void {
    const prior = this.#reading.sessionId;
    if (prior === sessionId) return;
    this.#dictation?.cancel();
    if (this.#call && prior) {
      this.#call.dispose();
      this.#call = undefined;
      this.#notifyCost(prior);
    }
    this.#retry = undefined;
    this.#publish({ ...IDLE, sessionId });
  }

  #notifyCost(sessionId: SessionId): void {
    for (const notify of this.#calls) notify(sessionId);
  }

  #publish(change: Partial<VoiceReading>): void {
    this.#reading = { ...this.#reading, ...change };
    for (const notify of this.#listeners) notify();
  }

  #target(press: SpeechPress): RecordingTarget {
    const { sessionId, clock } = press;
    return {
      bridge: this.#bridge,
      sessionId,
      clock,
      onLevel: (level) => {
        this.#level = level;
        for (const notify of this.#meter) notify();
      },
      onListening: (listening) => {
        this.#publish({
          listening,
          ...(listening === undefined && press.kind === "call" ? { press: undefined } : {}),
        });
      },
      onWords: (committed, interim) => this.#publish({ committed, interim }),
      onFailure: (failure) => this.report(sessionId, failure),
    };
  }

  #conversation(press: SpeechPress, held: HeldSpeech[] = []): Conversation {
    return (this.#call ??= new Conversation(this.#target(press), held, (failure, requests) => {
      this.#call = undefined;
      this.#notifyCost(press.sessionId);
      this.#publish({ interim: "", press: undefined, listening: undefined });
      if (failure) {
        if (requests.length) this.#retry = () => this.#conversation(press, requests).connect();
        this.report(press.sessionId, failure);
      }
    }));
  }
}

/** The one voice owner shared by the session, composer and inspector on this bridge. */
export const voices: KeyBoundHolder<PlatformBridge, VoiceController> = new KeyBoundHolder(
  (bridge) => new VoiceController(bridge),
);
