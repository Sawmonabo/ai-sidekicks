import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { useState } from "react";
import type { LowerCreditChoice } from "@ai-sidekicks/contracts/session/controls/events";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { SystemMessageContent } from "../content.js";

/** A suggestion never pauses the conversation. One answer settles all three actions. */
export function LowerCreditActions({
  offer,
}: {
  readonly offer: NonNullable<SystemMessageContent["lowerCredit"]>;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const locked = useConversationLock() !== undefined;
  const [pending, setPending] = useState(false);
  const [failure, setFailure] = useState<string>();
  const answer = async (choice: LowerCreditChoice) => {
    setPending(true);
    setFailure(undefined);
    try {
      const response = await callDaemon(bridge, "session.usage.respond", {
        sessionId: offer.sessionId,
        answer: { action: "lowerCredit", sourceDigest: offer.sourceDigest, choice },
      });
      if (response.status === "refused")
        setFailure(
          refusedActWords(
            choice === "switch" ? "switch models" : "save your choice",
            response.refusal,
          ),
        );
    } finally {
      setPending(false);
    }
  };
  return (
    <div className="meridian-system-message__actions">
      {offer.retryDismissal ? (
        !pending && <DismissAgain />
      ) : (
        <>
          <button
            className="meridian-action-button meridian-action-button--compact meridian-accent-fill"
            type="button"
            disabled={locked || pending || offer.applying}
            onClick={() => void answer("switch")}
          >
            Switch to {offer.displayName}
          </button>
          <button
            className="meridian-action-button meridian-action-button--compact meridian-action-button--outline"
            type="button"
            disabled={pending || offer.applying}
            onClick={() => void answer("keep")}
          >
            Keep current model
          </button>
          <button
            className="meridian-clickable-word"
            type="button"
            disabled={pending || offer.applying}
            onClick={() => void answer("never")}
          >
            Keep current model (never show again)
          </button>
        </>
      )}
      {failure && <AnnouncedLine element="span" words={failure} politeness="assertive" />}
    </div>
  );
}

// The session already kept its model. Retry only the app preference if that write failed.
function DismissAgain(): React.JSX.Element {
  const settings = useMachineSettings(usePlatformBridge());
  const refusal = settings.refusalFor("lowerCreditModelDismissed");
  return (
    <>
      {refusal
        ? refusedActWords("turn off suggestions", refusal)
        : "Turn off suggestions across all sessions"}
      <TryAgainButton
        disabled={settings.isPending("lowerCreditModelDismissed")}
        onPress={() => settings.choose("lowerCreditModelDismissed", true)}
      />
    </>
  );
}
