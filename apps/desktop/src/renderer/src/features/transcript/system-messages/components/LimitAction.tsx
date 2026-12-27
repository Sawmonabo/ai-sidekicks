import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { useState } from "react";
import type { AgentRunStepLimitReachedPayload } from "@ai-sidekicks/contracts/session/controls/events";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useSessionEntity } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { SystemMessageContent } from "../content.js";

/** Send Continue against the particular limit crossing, or open its matching inspector field. */
export function LimitAction({
  limit,
  session,
}: {
  readonly limit: NonNullable<SystemMessageContent["limit"]>;
  readonly session: SessionStore | undefined;
}): React.JSX.Element | null {
  const { paneOpenRequests } = useSessionDestinations();
  if (limit.kind === "steps")
    return session === undefined ? null : <ContinueRun event={limit.event} session={session} />;
  const { kind, sessionId } = limit;
  return (
    <LimitButton
      label="Raise limit"
      act={async () => {
        paneOpenRequests.request({
          sessionId,
          address: { kind: "inspect-session", action: "open" },
          inspectorFocus: kind,
        });
        return undefined;
      }}
    />
  );
}

/** Keep one limit action unavailable while it runs and announce a refusal in place. */
export function LimitButton({
  label,
  act,
  first = false,
  disabled = false,
}: {
  readonly label: string;
  readonly act: () => Promise<string | undefined>;
  readonly first?: boolean;
  readonly disabled?: boolean;
}): React.JSX.Element {
  const [pending, setPending] = useState(false);
  const [failure, setFailure] = useState<string>();
  return (
    <>
      {!first && " · "}
      <button
        type="button"
        className="meridian-clickable-word"
        disabled={pending || disabled}
        onClick={() => {
          setPending(true);
          setFailure(undefined);
          void act()
            .then(setFailure)
            .finally(() => setPending(false));
        }}
      >
        {label}
      </button>
      {failure === undefined ? null : (
        <AnnouncedLine element="span" words={failure} politeness="assertive" />
      )}
    </>
  );
}

function ContinueRun({
  event,
  session,
}: {
  readonly event: AgentRunStepLimitReachedPayload;
  readonly session: SessionStore;
}): React.JSX.Element | null {
  const bridge = usePlatformBridge();
  const locked = useConversationLock() !== undefined;
  const run = useSessionEntity(session, { kind: "run", id: event.runId });
  if (run?.state !== "interrupted" || run.runFacts?.isRewound) return null;
  return (
    <LimitButton
      label="Continue"
      disabled={locked}
      act={async () => {
        const answer = await callDaemon(bridge, "agent.run.resume", {
          targetRunId: event.runId,
          expectedRunVersion: event.runVersion,
        });
        return answer.status === "refused"
          ? refusedActWords("continue the run", answer.refusal)
          : undefined;
      }}
    />
  );
}
