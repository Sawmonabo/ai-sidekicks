import { useState } from "react";
import type { AgentRunStepLimitReachedPayload } from "@ai-sidekicks/contracts/session/controls/events";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import {
  NO_INSPECTED_CHECKOUT_SENTENCE,
  readSessionWorkspace,
} from "#renderer/services/daemon/session/workspace.js";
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
  const bridge = usePlatformBridge();
  const { paneOpenRequests } = useSessionDestinations();
  if (limit.kind === "steps")
    return session === undefined ? null : <ContinueRun event={limit.event} session={session} />;
  const { kind, sessionId } = limit;
  return (
    <LimitButton
      label="Raise limit"
      act={async () => {
        const workspace = await readSessionWorkspace(bridge, sessionId);
        if (workspace.status === "refused")
          return refusedActWords("open the inspector", workspace.refusal);
        if (!workspace.value) return NO_INSPECTED_CHECKOUT_SENTENCE;
        paneOpenRequests.request({
          sessionId,
          address: { kind: "inspector", entity: workspace.value },
          focusLimit: kind,
        });
        return undefined;
      }}
    />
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
  const run = useSessionEntity(session, { kind: "run", id: event.runId });
  if (run?.state !== "interrupted" || run.runFacts?.isRewound) return null;
  return (
    <LimitButton
      label="Continue"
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

function LimitButton({
  label,
  act,
}: {
  readonly label: string;
  readonly act: () => Promise<string | undefined>;
}): React.JSX.Element {
  const [pending, setPending] = useState(false);
  const [failure, setFailure] = useState<string>();
  return (
    <>
      {" · "}
      <button
        type="button"
        className="meridian-clickable-word"
        disabled={pending}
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
