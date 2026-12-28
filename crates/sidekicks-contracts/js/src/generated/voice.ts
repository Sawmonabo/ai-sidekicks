// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Voice, as a window drives it through the daemon: which session voice is on in, and its two mechanisms, dictation into the composer and a spoken call with the provider.

import type { SubscribeAcknowledgmentResponse } from "./jsonrpc/streaming.js";
import type { EmptyPayload } from "./method-descriptor.js";
import type { CredentialGeneration, ProviderAccountId } from "./provider/account/record.js";
import type { ProviderId } from "./provider/id.js";
import type { SessionId } from "./session/id.js";

/** The speech service's language codes, in the order listed in dictation settings. */
export const VOICE_DICTATION_LANGUAGES = [
  "en",
  "es",
  "fr",
  "ja",
  "de",
  "pt",
  "it",
  "ko",
  "hi",
  "id",
  "ru",
  "pl",
  "tr",
  "nl",
  "uk",
  "el",
  "cs",
  "da",
  "sv",
  "no",
] as const;

/** The bytes in one 100 ms frame of 16 kHz 16-bit mono audio. */
export const VOICE_DICTATION_FRAME_MAX_BYTES = 3200 as const;

/** Every reason an account is not entitled to voice, for the composer strip's refusal line. */
export const VOICE_ACCOUNT_NOT_ENTITLED_REASONS = ["signInKindNotEntitled"] as const;

/** Every reason a recording can end without its words, for the composer strip's refusal line. */
export const VOICE_DICTATION_FAILURE_REASONS = [
  "noSound",
  "noSpeech",
  "notSent",
  "signInRefused",
] as const;

/**
 * Where a message in the transcript came from when no one typed it: a voice call, heard or
 * spoken. A typed message carries no origin.
 */
export type MessageOrigin = "voice";
/**
 * A kind of voice a provider offers, which its section declares: the composer starts the
 * matching method, `voice.dictation.start` or `voice.call.start`.
 */
export type VoiceKind = "dictation" | "call";
/**
 * Why `voice.accountNotEntitled` refused: the account is signed in, but its provider gives its
 * sign-in kind no voice.
 */
export type VoiceAccountNotEntitledReason = "signInKindNotEntitled";
/**
 * How to change the selection. Neither action opens the microphone.
 */
export type VoiceAction = "prepare" | "clear";
/**
 * The committed state, returned by an update and sent first to every subscriber.
 */
export type VoiceState =
  | {
      state: "off";
    }
  | {
      state: "prepared";
      /**
       * The addressed conversation.
       */
      sessionId: SessionId;
      /**
       * The only operation that can start here.
       */
      kind: VoiceKind;
    };
/**
 * Why a recording ended without its words: only silent samples reached the microphone; sound but
 * no words; the connection failed after its one retry or was refused; the speech service refused
 * the account's sign-in.
 */
export type VoiceDictationFailureReason = "noSound" | "noSpeech" | "notSent" | "signInRefused";
/**
 * A recording's failure, or the speech service's own error in its own words.
 */
export type VoiceDictationFailure =
  | {
      /**
       * Why.
       */
      reason: VoiceDictationFailureReason;
    }
  | {
      /**
       * Always `serviceError`.
       */
      reason: "serviceError";
      /**
       * The service's words.
       */
      message: string;
    };
/**
 * One push of a `voice.dictation.subscribe` stream: `words` carries the settled words and the
 * words still in progress, which the draft shows in that order with a space between; `ended`
 * closes the recording, with its failure or `null`.
 */
export type VoiceDictationFrame =
  | {
      kind: "words";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The settled words.
       */
      committed: string;
      /**
       * The words still in progress.
       */
      inProgress: string;
    }
  | {
      kind: "ended";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * Its failure, or `null`.
       */
      failure: VoiceDictationFailure | null;
    };
/**
 * One push of a `voice.call.subscribe` stream: the call started; the words the call hears from the
 * person as they arrive, then settled; the voice's reply, settled; the call ended, with its cause.
 */
export type VoiceCallFrame =
  | {
      /**
       * The frame's kind.
       */
      kind: "started";
      /**
       * The session.
       */
      sessionId: SessionId;
    }
  | {
      /**
       * The frame's kind.
       */
      kind: "userTranscriptDelta";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The new words.
       */
      delta: string;
    }
  | {
      /**
       * The frame's kind.
       */
      kind: "userTranscriptDone";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The words.
       */
      text: string;
    }
  | {
      /**
       * The frame's kind.
       */
      kind: "agentTranscriptDone";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The words.
       */
      text: string;
    }
  | {
      /**
       * The frame's kind.
       */
      kind: "ended";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * Always `stopped`.
       */
      cause: "stopped";
    }
  | {
      /**
       * The frame's kind.
       */
      kind: "ended";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * Always `closed`.
       */
      cause: "closed";
      /**
       * The provider's reason, or `null`.
       */
      reason: string | null;
    }
  | {
      /**
       * The frame's kind.
       */
      kind: "ended";
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * Always `error`.
       */
      cause: "error";
      /**
       * The provider's words.
       */
      message: string;
    };
/**
 * A provider setting follows the displayed account. A conversation follows its own service.
 */
export type VoiceListTarget =
  | {
      account: ProviderAccountId;
    }
  | {
      session: SessionId;
    };

/**
 * An entitlement refusal names the sign-in checked, even when preparation leaves voice off.
 */
export interface VoiceAccountNotEntitledDetails {
  /**
   * Why.
   */
  reason: VoiceAccountNotEntitledReason;
  /**
   * Never show this refusal against a different payer or a subsequent sign-in.
   */
  binding: VoiceBinding;
}
/**
 * The target of a selection or clear. A delayed clear cannot stop a different selection.
 */
export interface VoiceStateUpdateRequest {
  /**
   * Whether to prepare or clear.
   */
  action: VoiceAction;
  /**
   * The addressed conversation.
   */
  sessionId: SessionId;
  /**
   * The action selected by the person.
   */
  kind: VoiceKind;
}
/**
 * The private address of one recording or call, never published on the state stream.
 */
export interface VoiceOperation {
  /**
   * Minted afresh by the window for each start.
   */
  operationId: string;
}
/**
 * The account the person began speaking on. The daemon verifies all four facts against
 * the session and registry before admitting an offer or a recording, including retries.
 */
export interface VoiceBinding {
  /**
   * Provider selected by the lead.
   */
  provider: ProviderId;
  /**
   * Payer selected by the lead or resolved from the current account.
   */
  accountId: ProviderAccountId;
  /**
   * A new login under the same account cannot take an earlier gesture.
   */
  credentialGeneration: CredentialGeneration;
  /**
   * Whether this selection stays on the account when its provider's default changes.
   */
  pinned: boolean;
}
/**
 * `voice.dictation.start`: starts a recording in a session whose voice is dictation.
 */
export interface VoiceDictationStartRequest {
  /**
   * Original selection at microphone capture.
   */
  binding: VoiceBinding;
  /**
   * The window’s private id for this start.
   */
  operationId: string;
  /**
   * The session.
   */
  sessionId: SessionId;
}
/**
 * `voice.dictation.write`: one frame of the recording's audio, 16 kHz 16-bit mono PCM, at most
 * 100 ms of it, in whole samples.
 */
export interface VoiceDictationWriteRequest {
  /**
   * The window’s private id for this start.
   */
  operationId: string;
  /**
   * The frame's place in the recording, counted from 0.
   */
  sequenceNumber: number;
  /**
   * The frame, at least one whole sample; an odd length would end mid-sample.
   */
  audio: Uint8Array;
}
/**
 * `voice.dictation.stop`: stops the recording; `cancel` drops it, and its words with it.
 */
export interface VoiceDictationStopRequest {
  /**
   * The window’s private id for this start.
   */
  operationId: string;
  /**
   * Whether to drop the recording.
   */
  cancel: boolean;
}
/**
 * `voice.call.start`: starts a call in a session whose voice is a spoken call, with the window's
 * WebRTC offer.
 */
export interface VoiceCallStartRequest {
  /**
   * Original selection, including on a redial.
   */
  binding: VoiceBinding;
  /**
   * The window’s private id for this start.
   */
  operationId: string;
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The window's offer.
   */
  offerSdp: string;
}
/**
 * The provider's WebRTC answer to the window's offer.
 */
export interface VoiceCallStartResponse {
  /**
   * The answer.
   */
  answerSdp: string;
}
/**
 * `voice.list` reads the provider's selection for the next call.
 */
export interface VoiceListRequest {
  /**
   * The provider.
   */
  provider: ProviderId;
  /**
   * The setting the person opened.
   */
  target: VoiceListTarget;
}
/**
 * The provider's display name for the next call, when known.
 */
export interface VoiceListResponse {
  /**
   * `null` when the account changed or its live service cannot confirm the selection.
   */
  selectedName: string | null;
}

export { validateVoiceKind } from "./checks/voice.js";

/** The methods of {@link VOICE_METHOD_DESCRIPTORS}, each with its kind. */
export interface VoiceMethodDescriptors {
  readonly "voice.state.update": {
    readonly method: "voice.state.update";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "voice.state.subscribe": {
    readonly method: "voice.state.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "voice.dictation.start": {
    readonly method: "voice.dictation.start";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "voice.dictation.write": {
    readonly method: "voice.dictation.write";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "voice.dictation.stop": {
    readonly method: "voice.dictation.stop";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "voice.dictation.subscribe": {
    readonly method: "voice.dictation.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "voice.call.start": {
    readonly method: "voice.call.start";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "voice.call.stop": {
    readonly method: "voice.call.stop";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "voice.call.subscribe": {
    readonly method: "voice.call.subscribe";
    readonly procedureType: "subscription";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "voice.list": {
    readonly method: "voice.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link VOICE_METHOD_DESCRIPTORS}. */
export interface VoiceMethodTypes {
  readonly "voice.state.update": {
    readonly params: VoiceStateUpdateRequest;
    readonly result: VoiceState;
  };
  readonly "voice.state.subscribe": {
    readonly params: EmptyPayload;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: VoiceState;
  };
  readonly "voice.dictation.start": {
    readonly params: VoiceDictationStartRequest;
    readonly result: EmptyPayload;
  };
  readonly "voice.dictation.write": {
    readonly params: VoiceDictationWriteRequest;
    readonly result: EmptyPayload;
  };
  readonly "voice.dictation.stop": {
    readonly params: VoiceDictationStopRequest;
    readonly result: EmptyPayload;
  };
  readonly "voice.dictation.subscribe": {
    readonly params: VoiceOperation;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: VoiceDictationFrame;
  };
  readonly "voice.call.start": {
    readonly params: VoiceCallStartRequest;
    readonly result: VoiceCallStartResponse;
  };
  readonly "voice.call.stop": { readonly params: VoiceOperation; readonly result: EmptyPayload };
  readonly "voice.call.subscribe": {
    readonly params: VoiceOperation;
    readonly result: SubscribeAcknowledgmentResponse;
    readonly emission: VoiceCallFrame;
  };
  readonly "voice.list": { readonly params: VoiceListRequest; readonly result: VoiceListResponse };
}
/** The `voice.*` methods. */
export const VOICE_METHOD_DESCRIPTORS: VoiceMethodDescriptors = /* @__PURE__ */ Object.freeze({
  "voice.state.update": /* @__PURE__ */ Object.freeze({
    method: "voice.state.update",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "voice.state.subscribe": /* @__PURE__ */ Object.freeze({
    method: "voice.state.subscribe",
    procedureType: "subscription",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "voice.dictation.start": /* @__PURE__ */ Object.freeze({
    method: "voice.dictation.start",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "voice.dictation.write": /* @__PURE__ */ Object.freeze({
    method: "voice.dictation.write",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "voice.dictation.stop": /* @__PURE__ */ Object.freeze({
    method: "voice.dictation.stop",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "voice.dictation.subscribe": /* @__PURE__ */ Object.freeze({
    method: "voice.dictation.subscribe",
    procedureType: "subscription",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "voice.call.start": /* @__PURE__ */ Object.freeze({
    method: "voice.call.start",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "voice.call.stop": /* @__PURE__ */ Object.freeze({
    method: "voice.call.stop",
    procedureType: "mutation",
    mutating: true,
    keyed: false,
    takesCallSlot: true,
  }),
  "voice.call.subscribe": /* @__PURE__ */ Object.freeze({
    method: "voice.call.subscribe",
    procedureType: "subscription",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
  "voice.list": /* @__PURE__ */ Object.freeze({
    method: "voice.list",
    procedureType: "query",
    mutating: false,
    keyed: false,
    takesCallSlot: true,
  }),
});
