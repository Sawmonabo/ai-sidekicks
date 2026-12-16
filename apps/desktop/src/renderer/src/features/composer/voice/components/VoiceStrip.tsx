import { useSyncExternalStore } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { providerSentences, refusedActWords } from "#renderer/lib/code-words.js";
import { listedAccount } from "#renderer/lib/provider-accounts/listing.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { signInRequests } from "#renderer/registries/screens/provider-settings.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { createProviderAccountRead } from "#renderer/services/provider-accounts/reading.js";
import type { VoiceController, VoiceNotice } from "#renderer/services/voice/controller.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { useVoice } from "../hooks/useVoice.js";
import "./VoiceStrip.css";

/** The microphone, and a single line for the last refusal in this conversation. */
export function VoiceStrip({
  bridge,
  sessionId,
  frameStore,
}: Pick<ComposerProps, "bridge" | "frameStore"> & {
  readonly sessionId: SessionId;
}): React.JSX.Element | null {
  const { value, state, active, provider, accountId } = useVoice(bridge, sessionId);
  const owner = useOwnerWindow();
  const clock = useClock();
  const issue = state?.notice?.sessionId === sessionId ? state.notice.value : undefined;
  const needsAccount = issue?.reason === "notEntitled" || issue?.reason === "signInRefused";
  const registry = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    needsAccount ? sessionId : undefined,
    () => (needsAccount ? createProviderAccountRead(bridge, clock) : undefined),
  );
  if (!state || !value || (!active && !issue)) return null;
  const accounts = registry.state.kind === "loaded" ? registry.state.value : undefined;
  const selected =
    accountId ??
    accounts?.readiness.find((entry) => entry.provider === provider?.provider)?.resolvedAccountId;
  const account = accounts?.accounts.find((entry) => entry.accountId === selected);
  const name = account && provider ? listedAccount(account, provider)?.label : undefined;
  const settings = bridge.app.microphoneSettings;
  const listening = active && state.listening !== undefined;
  const line = issue
    ? describeNotice(issue, name ?? provider?.name ?? "this account")
    : listening
      ? "Listening…"
      : "Voice on";
  return (
    <AnnouncedLine
      element="span"
      className="meridian-composer-voice"
      words={line}
      politeness={issue && issue.reason !== "notice" ? "assertive" : "polite"}
    >
      {listening ? <Level controller={value} /> : null}
      {line}
      {issue?.reason === "notSent" ? (
        <TryAgainButton onPress={() => value.retry(sessionId)} />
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
      {issue?.reason === "signInRefused" && selected ? (
        <TryAgainButton
          word="Sign in again"
          onPress={() => signInRequests.open(owner, frameStore, selected)}
        />
      ) : null}
      {needsAccount && registry.state.kind === "failed" ? (
        <>
          <span>{refusedActWords("load accounts", registry.state.refusal)}</span>
          <TryAgainButton onPress={() => registry.read?.refresh("user-request")} />
        </>
      ) : null}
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
    case "notOn":
      return "Voice is off";
    case "notEntitled":
      return `Voice isn't available on ${account}`;
    case "microphone":
      return "Microphone access is off for this app";
    case "signInRefused":
      return `Dictation couldn't sign in to ${account}`;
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
