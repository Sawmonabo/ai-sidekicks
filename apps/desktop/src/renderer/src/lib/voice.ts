import type { VoiceMode } from "@ai-sidekicks/contracts/machine/settings";
import {
  VOICE_CALL_LABEL,
  VOICE_DICTATE_LABEL,
  VOICE_HOLD_HINT,
  VOICE_TAP_HINT,
} from "@ai-sidekicks/contracts/transcript/search";
import type { VoiceKind } from "@ai-sidekicks/contracts/voice";

const DICTATE_WORD = "dictate";
const CALL_WORD = "call";

/** One spelling for the action in the picker, the voice line and the session notice. */
export const VOICE_ACTIONS: {
  readonly dictation: {
    readonly word: typeof DICTATE_WORD;
    readonly label: typeof VOICE_DICTATE_LABEL;
  };
  readonly call: { readonly word: typeof CALL_WORD; readonly label: typeof VOICE_CALL_LABEL };
} = {
  dictation: { word: DICTATE_WORD, label: VOICE_DICTATE_LABEL },
  call: { word: CALL_WORD, label: VOICE_CALL_LABEL },
} as const satisfies Record<VoiceKind, { word: string; label: string }>;

/** Resolve a typed action independently of the current session's available subset. */
export function voiceKindForWord(word: string): VoiceKind | undefined {
  return (Object.keys(VOICE_ACTIONS) as VoiceKind[]).find(
    (kind) => VOICE_ACTIONS[kind].word === word,
  );
}

/** Preparation leaves the microphone off until this gesture. */
export function voiceHint(kind: VoiceKind, mode: VoiceMode): string {
  const hint = mode === "hold" ? VOICE_HOLD_HINT : VOICE_TAP_HINT;
  return `${VOICE_ACTIONS[kind].label} · ${hint}`;
}
