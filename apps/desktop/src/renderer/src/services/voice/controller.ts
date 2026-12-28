import type { VoiceMode } from "@ai-sidekicks/contracts/machine/settings";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { VoiceBinding, VoiceKind, VoiceState } from "@ai-sidekicks/contracts/voice";
import { VOICE_STATE_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { Clock } from "#renderer/lib/clock.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { KeyBoundHolder } from "#renderer/lib/key-bound-holder.js";
import type { WireVoiceBinding } from "#renderer/lib/refusal/extensions.js";
import { voiceKindForWord } from "#renderer/lib/voice.js";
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
  readonly binding: VoiceBinding;
  readonly insert: SpokenInsertion;
  readonly isCurrent: () => boolean;
  readonly commit: (words: string | undefined) => void;
}

/** The line only shows a refusal in the session that made the request. */
export type VoiceNotice =
  | (VoiceFailure & { readonly binding?: WireVoiceBinding })
  | { readonly reason: "notice"; readonly words: string };

/** Calls, settling words and the visible microphone belong to the active session alone. */
export interface VoiceReading {
  readonly selection: VoiceState;
  readonly press: SpeechPress | undefined;
  readonly listening: VoiceMode | "draining" | undefined;
  readonly call: "connecting" | "connected" | undefined;
  readonly committed: string;
  readonly interim: string;
  readonly notice: { sessionId: SessionId; value: VoiceNotice; retryable: boolean } | undefined;
}

const IDLE: VoiceReading = {
  selection: { state: "off" },
  press: undefined,
  listening: undefined,
  call: undefined,
  committed: "",
  interim: "",
  notice: undefined,
};

/** One device's peer and recording, kept while the person looks at another conversation. */
export class VoiceController {
  readonly #bridge: PlatformBridge;
  readonly #listeners = new Emitter<void>("voice change");
  readonly #meter = new Emitter<void>("microphone level");
  #release: Unsubscribe | undefined;
  #reading = IDLE;
  #level = 0;
  #dictation: Dictation | undefined;
  #binding: VoiceBinding | undefined;
  #call: Conversation | undefined;
  #ending: Promise<boolean> | undefined;
  #retry: (() => void) | undefined;
  #commands: Promise<VoiceState | undefined> | undefined;
  #stateFailure: string | undefined;
  #disposed = false;

  snapshot = (): VoiceReading => this.#reading;

  level = (): number => this.#level;
  subscribe = (notify: () => void): Unsubscribe => this.#listeners.subscribe(notify);
  subscribeLevel = (notify: () => void): Unsubscribe => this.#meter.subscribe(notify);

  constructor(bridge: PlatformBridge) {
    this.#bridge = bridge;
  }

  kindFor(sessionId: string): VoiceKind | undefined {
    const { selection } = this.#reading;
    return selection.state === "prepared" && selection.sessionId === sessionId
      ? selection.kind
      : undefined;
  }

  start(): void {
    if (this.#release || this.#disposed) return;
    // A first-line command may arrive before a composer has subscribed to the device's state.
    this.#queue(
      new Promise<VoiceState | undefined>((resolve) => {
        const release = openReopeningSubscription({
          signal: this.#bridge.transportReconnect,
          subject: VOICE_STATE_STREAM,
          firstOpenFailure: "refuseAndRetry",
          open: (deliver, end) =>
            this.#bridge.daemon.subscribe(VOICE_STATE_STREAM, {}, deliver, end),
          onFrame: (message) => {
            this.#stateFailure = undefined;
            this.#move(message as VoiceState);
            resolve(this.#reading.selection);
          },
          onReopenRefusal: (failure) => {
            if (!failure) return;
            this.#stateFailure = refusedActWords("check voice", failure);
            const { selection } = this.#reading;
            if (selection.state === "prepared")
              this.report(selection.sessionId, { reason: "notice", words: this.#stateFailure });
            resolve(undefined);
          },
        });
        const close = () => {
          release();
          resolve(undefined);
        };
        if (this.#disposed) close();
        else this.#release = close;
      }),
    );
  }

  command(sessionId: SessionId, argument: string): Promise<boolean> | undefined {
    if (this.#disposed) return Promise.resolve(false);
    if (argument === "tap" || argument === "hold") return this.#saveMode(sessionId, argument);
    const off = argument === "off";
    const requested = voiceKindForWord(argument);
    if (!off && !requested) return undefined;
    this.start();
    // A clear waits for the initial reading or the preceding local prepare. Once addressed, it
    // cannot follow a newer selection made by another window while this request was waiting.
    const prior = this.#commands ?? Promise.resolve(this.#reading.selection);
    const result = prior.then(async (selection) => {
      if (this.#disposed) return undefined;
      this.dismiss(sessionId);
      const kind =
        requested ??
        (selection?.state === "prepared" && selection.sessionId === sessionId
          ? selection.kind
          : undefined);
      if (this.#stateFailure || !kind || (off && this.kindFor(sessionId) !== kind)) {
        this.report(sessionId, {
          reason: "notice",
          words: this.#stateFailure ?? (kind ? "The voice action changed" : "Voice is already off"),
        });
        return undefined;
      }
      const before = this.#reading.selection;
      const answer = await callDaemon(this.#bridge, "voice.state.update", {
        sessionId,
        kind,
        action: off ? "clear" : "prepare",
      });
      if (this.#disposed) return undefined;
      if (answer.status === "served") {
        if (before === this.#reading.selection) this.#move(answer.value);
        return answer.value;
      }
      const failure = startFailure(answer.refusal, kind);
      this.report(
        sessionId,
        failure.reason === "notSent" || failure.reason === "signInRefused"
          ? {
              reason: "notice",
              words: refusedActWords(off ? "turn off voice" : "prepare voice", answer.refusal),
            }
          : failure,
      );
      return undefined;
    });
    this.#queue(result);
    return result.then((answer) => answer !== undefined);
  }

  report(sessionId: SessionId, value: VoiceNotice, retry?: () => void): void {
    if (this.#disposed) return;
    this.#retry = retry;
    this.#publish({ notice: { sessionId, value, retryable: !!retry } });
  }

  dismiss(sessionId: SessionId): void {
    if (this.#reading.notice?.sessionId === sessionId) {
      this.#retry = undefined;
      this.#publish({ notice: undefined });
    }
  }

  checkBinding(sessionId: SessionId, binding: VoiceBinding | undefined): void {
    if (!this.kindFor(sessionId) || !this.#binding || sameBinding(this.#binding, binding)) return;
    // A live peer and audio retained for retry must never cross an account change.
    this.#close();
    this.#publish({ ...IDLE, selection: this.#reading.selection });
  }

  begin(press: SpeechPress, previous?: readonly Uint8Array[]): void {
    if (
      this.#disposed ||
      this.#stateFailure ||
      this.kindFor(press.sessionId) !== press.kind ||
      this.#reading.press ||
      !press.isCurrent()
    )
      return;
    this.checkBinding(press.sessionId, press.binding);
    this.#ending = undefined;
    this.#binding = press.binding;
    this.dismiss(press.sessionId);
    this.#publish({ press });
    if (this.#disposed) return;
    try {
      if (press.kind === "call") {
        void this.#conversation(press)?.begin(press.mode, press.isCurrent);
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
            this.report(
              press.sessionId,
              failure,
              frames.length
                ? () => {
                    if (press.isCurrent()) this.begin(press, frames);
                    else
                      this.report(press.sessionId, {
                        reason: "notice",
                        words: "Draft changed · Dictate again",
                      });
                  }
                : undefined,
            );
          },
        },
        (words) => {
          if (this.#dictation !== recording) return;
          this.#dictation = undefined;
          this.#publish({ press: undefined, committed: "", interim: "" });
          if (!this.#disposed) press.commit(words);
        },
      );
      this.#dictation = recording;
      void recording.begin(press.mode, previous);
    } catch (error) {
      this.#publish({ press: undefined });
      this.report(press.sessionId, captureFailure(error));
      if (!this.#disposed) press.commit(undefined);
    }
  }

  retry(sessionId: SessionId, binding: VoiceBinding | undefined): void {
    if (
      this.#stateFailure ||
      this.#reading.notice?.sessionId !== sessionId ||
      !binding ||
      !sameBinding(this.#binding, binding)
    )
      return;
    const retry = this.#retry;
    this.dismiss(sessionId);
    if (!this.kindFor(sessionId)) return;
    try {
      retry?.();
    } catch (error) {
      this.report(sessionId, captureFailure(error));
    }
  }

  silence(sessionId: SessionId): void {
    if (this.kindFor(sessionId) === "call") this.#call?.silence();
  }

  stop(press: SpeechPress): void {
    if (this.#reading.press !== press) return;
    this.#dictation?.stop();
    this.#call?.stop();
    // Mute immediately. Keep the press cancellable until its last frame leaves the worklet.
    if (press.kind === "call" && this.#reading.listening === "tap")
      this.#publish({ listening: "draining" });
  }

  cancel(press: SpeechPress): void {
    if (this.#reading.press !== press) return;
    this.#dictation?.cancel();
    this.#call?.cancel();
  }

  endCall(sessionId: SessionId): void {
    if (this.kindFor(sessionId) !== "call" || !this.#call) return;
    this.#close(sessionId);
    this.#publish({ ...IDLE, selection: this.#reading.selection });
  }

  dispose(): void {
    if (this.#disposed) return;
    this.#disposed = true;
    this.#release?.();
    this.#release = undefined;
    this.#close();
    this.#reading = IDLE;
    this.#level = 0;
    this.#listeners.clear();
    this.#meter.clear();
  }

  #queue(result: Promise<VoiceState | undefined>): void {
    this.#commands = result;
    const clear = () => {
      if (this.#commands === result) this.#commands = undefined;
    };
    void result.then(clear, clear);
  }

  async #saveMode(sessionId: SessionId, mode: VoiceMode): Promise<boolean> {
    const store = machineSettingsHolder.acquireIfLive(this.#bridge);
    if (!store) return false;
    store.start();
    if (store.snapshot().pendingMembers.has("voice")) {
      this.report(sessionId, { reason: "notice", words: "Waiting for voice settings" });
      return false;
    }
    this.dismiss(sessionId);
    await store.choose("voice", { mode });
    if (this.#disposed) return false;
    const failure = store.snapshot().refusalByMember.get("voice");
    if (failure) {
      this.report(sessionId, {
        reason: "notice",
        words: refusedActWords("save voice settings", failure),
      });
      return false;
    }
    return true;
  }

  #move(selection: VoiceState): void {
    if (
      selection.state === "off"
        ? this.#reading.selection.state === "off"
        : this.kindFor(selection.sessionId) === selection.kind
    )
      return;
    this.#close();
    this.#publish({ ...IDLE, selection });
  }

  #close(explicitEnd?: SessionId): void {
    const recording = this.#dictation;
    this.#dictation = undefined;
    recording?.cancel();
    const call = this.#call;
    this.#call = undefined;
    const stopped = call?.dispose();
    this.#retry = undefined;
    this.#ending = undefined;
    if (explicitEnd === undefined || !stopped) {
      this.#binding = undefined;
      return;
    }
    // Keep the old binding through settlement. A new press, selection or
    // sign-in retires this notice without delaying release of local audio.
    this.#ending = stopped;
    void stopped.then((confirmed) => {
      if (this.#ending !== stopped) return;
      this.#ending = undefined;
      this.#binding = undefined;
      if (!confirmed && this.kindFor(explicitEnd) === "call") {
        this.report(explicitEnd, {
          reason: "notice",
          words: "Audio stopped here · Couldn’t confirm the call ended",
        });
      }
    });
  }

  #publish(change: Partial<VoiceReading>): void {
    if (this.#disposed) return;
    this.#reading = { ...this.#reading, ...change };
    this.#listeners.emit();
  }

  #target(
    {
      sessionId,
      clock,
      kind,
      binding,
    }: Pick<SpeechPress, "sessionId" | "clock" | "kind" | "binding">,
    current: () => boolean,
  ): RecordingTarget {
    return {
      bridge: this.#bridge,
      sessionId,
      binding,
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
        if (current()) this.report(sessionId, recordingNotice(failure, binding));
      },
    };
  }

  #conversation(
    {
      sessionId,
      clock,
      kind,
      binding,
    }: Pick<SpeechPress, "sessionId" | "clock" | "kind" | "binding">,
    held: HeldSpeech[] = [],
  ): Conversation | undefined {
    if (this.#call) return this.#call;
    this.#ending = undefined;
    const press = { sessionId, clock, kind, binding };
    const ended = (failure: VoiceFailure | undefined, requests: HeldSpeech[]): void => {
      this.#call = undefined;
      this.#publish({ interim: "", press: undefined, listening: undefined, call: undefined });
      if (failure?.reason === "callFailed") {
        this.report(sessionId, failure, () => this.#conversation(press, requests)?.connect());
      } else if (failure) this.report(sessionId, recordingNotice(failure, binding));
    };
    let call: Conversation;
    const current = () => this.#call === call;
    try {
      call = new Conversation(
        this.#target(press, current),
        held,
        () => {
          if (current()) this.#publish({ call: "connected" });
        },
        (failure, requests) => {
          if (current()) ended(failure, requests);
        },
      );
    } catch {
      ended({ reason: "callFailed", wasConnected: false }, held);
      return undefined;
    }
    this.#call = call;
    this.#publish({ call: "connecting" });
    return call;
  }
}

/** The one voice owner shared by the session and composer on this bridge. */
export const voices: KeyBoundHolder<PlatformBridge, VoiceController> = new KeyBoundHolder(
  (bridge) => new VoiceController(bridge),
  (bridge) => bridge.remote?.view,
);

/** A voice result only belongs to its original provider, payer, sign-in and pin. */
export function sameBinding(
  left: WireVoiceBinding | undefined,
  right: VoiceBinding | undefined,
): boolean {
  return (
    left !== undefined &&
    right !== undefined &&
    left.accountId === right.accountId &&
    left.credentialGeneration === right.credentialGeneration &&
    left.provider === right.provider &&
    left.pinned === right.pinned
  );
}

// A sign-in refusal can arrive after capture ended. Name the account that started it.
function recordingNotice(failure: VoiceFailure, binding: VoiceBinding): VoiceNotice {
  return failure.reason === "signInRefused" ? { reason: failure.reason, binding } : failure;
}
