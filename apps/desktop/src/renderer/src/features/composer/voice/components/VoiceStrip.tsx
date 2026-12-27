import { useEffect, useSyncExternalStore } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { providerSentences } from "#renderer/lib/code-words.js";
import { listedAccount } from "#renderer/lib/provider-accounts/listing.js";
import { VOICE_ACTIONS, voiceHint } from "#renderer/lib/voice.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { signInRequests } from "#renderer/registries/screens/provider-settings.js";
import {
  sameBinding,
  type VoiceController,
  type VoiceNotice,
} from "#renderer/services/voice/controller.js";
import { useVoice } from "../hooks/useVoice.js";
import "./VoiceStrip.css";

/** The microphone, and a single line for the last refusal in this conversation. */
export function VoiceStrip({
  bridge,
  sessionId,
  frameStore,
  toggleVoice,
}: Pick<ComposerProps, "bridge" | "frameStore"> & {
  readonly sessionId: SessionId;
  readonly toggleVoice: React.RefObject<(() => void) | undefined>;
}): React.JSX.Element | null {
  const {
    value,
    state,
    active,
    provider,
    accountId,
    kind,
    mode,
    ready,
    binding,
    registry,
    resolving,
  } = useVoice(bridge, sessionId);
  const notice = state?.notice?.sessionId === sessionId ? state.notice : undefined;
  const stale =
    notice?.value.reason === "notEntitled" && !sameBinding(notice.value.binding, binding);
  useEffect(() => {
    if (stale && !resolving && value && value.snapshot().notice === notice)
      value.dismiss(sessionId);
  }, [stale, resolving, value, notice, sessionId]);
  const issue = stale ? undefined : notice?.value;
  if (!state || !value || (!active && !issue)) return null;
  const accounts = registry.state.kind === "loaded" ? registry.state.value : undefined;
  const account = accounts?.accounts.find((entry) => entry.accountId === accountId);
  const name = account && provider ? listedAccount(account, provider)?.label : undefined;
  const settings = bridge.app.microphoneSettings;
  const draining = active && state.listening === "draining";
  const listening = active && !draining && state.listening !== undefined;
  const call = active ? state.call : undefined;
  const mic = listening
    ? "Mic on"
    : draining && call === "connected"
      ? "Muted · Sending…"
      : "Muted";
  const action = kind ? VOICE_ACTIONS[kind].label : "Voice";
  const status =
    call && kind
      ? `${listening || draining ? action : voiceHint(kind, mode)} · ${call === "connecting" ? "Connecting… · " : ""}${mic}`
      : listening
        ? `${action} · Listening…`
        : resolving
          ? "Checking voice…"
          : kind && ready
            ? voiceHint(kind, mode)
            : "Voice isn’t available in this session";
  const failure = issue && describeNotice(issue, name ?? provider?.name ?? "this account");
  const line = failure && active ? `${status} · ${failure}` : (failure ?? status);
  const pressed = active && state.press !== undefined;
  const toggle = pressed
    ? kind === "call" && state.press?.mode === "tap"
      ? "Mute"
      : "Stop"
    : call
      ? "Unmute"
      : "Start";
  return (
    <AnnouncedLine
      element="span"
      className="meridian-composer-voice"
      words={line}
      politeness={issue && issue.reason !== "notice" ? "assertive" : "polite"}
    >
      {listening ? <Level controller={value} /> : null}
      {kind && ready ? (
        <button
          type="button"
          className="meridian-clickable-word"
          aria-label={draining ? status : `${toggle} · ${status}`}
          aria-disabled={draining || undefined}
          onClick={draining ? undefined : () => toggleVoice.current?.()}
        >
          {status}
        </button>
      ) : active ? (
        status
      ) : null}
      {failure}
      {call ? (
        <button
          type="button"
          className="meridian-clickable-word"
          onClick={() => value.endCall(sessionId)}
        >
          End call
        </button>
      ) : null}
      {notice?.retryable && ready ? (
        <TryAgainButton onPress={() => value.retry(sessionId, binding)} />
      ) : null}
      {issue?.reason === "microphone" && settings ? (
        <button
          type="button"
          className="meridian-clickable-word"
          onClick={() => {
            void bridge.native.openExternal(settings).catch(() =>
              value.report(sessionId, {
                reason: "notice",
                words: "Couldn't open microphone settings",
              }),
            );
          }}
        >
          Open settings
        </button>
      ) : null}
      {issue?.reason === "signInRefused" && account ? (
        <TryAgainButton
          word="Sign in again"
          onPress={() => signInRequests.open(frameStore, account.accountId)}
        />
      ) : null}
      {registry.failure && <InlineRefusal {...registry.failure} />}
    </AnnouncedLine>
  );
}

function describeNotice(notice: VoiceNotice, account: string): string {
  switch (notice.reason) {
    case "notice":
      return notice.words;
    case "noSound":
      return "No sound reached the microphone · Check the input device";
    case "noSpeech":
      return "No speech heard";
    case "notSent":
      return "Couldn't send dictation";
    case "callFailed":
      return notice.wasConnected ? "Call disconnected" : "Couldn't start the call";
    case "unavailable":
      return `${VOICE_ACTIONS[notice.kind].label} isn’t available in this session`;
    case "notOn":
      return "Voice is off";
    case "notEntitled":
      return notice.kind === "dictation"
        ? `Dictation isn't available on ${account}`
        : `Live calls aren't available on ${account}`;
    case "microphone":
      return "Microphone access is off for this app";
    case "signInRefused":
      return `Couldn’t sign in to ${account}`;
    case "serviceError":
      return providerSentences(notice.message);
  }
}

function Level({ controller }: { readonly controller: VoiceController }): React.JSX.Element {
  const level = useSyncExternalStore(controller.subscribeLevel, controller.level);
  return (
    <span
      aria-hidden="true"
      className="meridian-composer-voice__level"
      style={{ transform: `scale(${1 + level})` }}
    />
  );
}
