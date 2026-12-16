import type { VoiceKind } from "@ai-sidekicks/contracts/voice";
import type { SettingsControl } from "../../types.js";
import { voiceControlId } from "#renderer/routing/readers.js";

/** The provider settings that can be reached from an active conversation. */
export const VOICE_CONTROLS: Readonly<Record<VoiceKind, SettingsControl>> = {
  dictation: { id: voiceControlId("dictation"), label: "Dictation language" },
  call: { id: voiceControlId("call"), label: "Voice" },
};
