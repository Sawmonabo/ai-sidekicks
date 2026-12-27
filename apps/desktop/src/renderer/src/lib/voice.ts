import type { VoiceMode } from "@ai-sidekicks/contracts/machine/settings";
import {
  VOICE_CALL_LABEL,
  VOICE_DICTATE_LABEL,
  VOICE_HOLD_HINT,
  VOICE_TAP_HINT,
} from "@ai-sidekicks/contracts/transcript/search";
import type { VoiceKind } from "@ai-sidekicks/contracts/voice";

/** One spelling for the action in the picker, the voice line and the session notice. */
export const VOICE_ACTIONS = {
  dictation: { word: "dictate", label: VOICE_DICTATE_LABEL },
  call: { word: "call", label: VOICE_CALL_LABEL },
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
