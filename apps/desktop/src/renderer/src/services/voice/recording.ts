import type { VoiceMode } from "@ai-sidekicks/contracts/machine/settings";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { VoiceBinding, VoiceDictationFailure, VoiceKind } from "@ai-sidekicks/contracts/voice";
import type { ExtendedRefusal, WireVoiceBinding } from "#renderer/lib/refusal/extensions.js";
import type { Clock } from "#renderer/lib/clock.js";
import type { PlatformBridge } from "../platform/bridge.js";

/** A recording's service failure or the window's local capture or permission failure. */
export type VoiceFailure =
  | VoiceDictationFailure
  | { reason: "microphone" | "notOn" }
  | { reason: "notEntitled"; kind: VoiceKind; binding: WireVoiceBinding }
  | { reason: "unavailable"; kind: VoiceKind }
  | { reason: "callFailed"; wasConnected: boolean };

/** A voice operation is tied to its originating conversation through every asynchronous step. */
export interface RecordingTarget {
  readonly sessionId: SessionId;
  readonly binding: VoiceBinding;
  readonly bridge: PlatformBridge;
  readonly clock: Clock;
  readonly onLevel: (level: number) => void;
  readonly onWords: (committed: string, interim: string) => void;
  readonly onListening: (mode: VoiceMode | undefined) => void;
  readonly onFailure: (failure: VoiceFailure) => void;
}

/** How the service declined to start. All other failures have the same retry control. */
export function startFailure(
  { code, voiceBinding }: ExtendedRefusal,
  kind: VoiceKind,
): VoiceFailure {
  switch (code) {
    case "voice.accountNotEntitled":
      return voiceBinding
        ? { reason: "notEntitled", kind, binding: voiceBinding }
        : { reason: "unavailable", kind };
    case "voice.notOn":
      return { reason: "notOn" };
    case "provider.capability.unsupported":
      return { reason: "unavailable", kind };
    case "provider.account.signInInFlight":
    case "provider.account.notAuthenticated":
      return { reason: "signInRefused" };
    default:
      return { reason: "notSent" };
  }
}

/** The host denied access, or the input is missing or could not be read. */
export function captureFailure(error: unknown): VoiceFailure {
  return error instanceof DOMException &&
    (error.name === "NotAllowedError" || error.name === "SecurityError")
    ? { reason: "microphone" }
    : { reason: "noSound" };
}
