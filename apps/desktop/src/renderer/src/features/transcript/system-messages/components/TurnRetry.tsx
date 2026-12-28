import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useState, useSyncExternalStore } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { readTurnInput } from "#renderer/services/daemon/session/turn-input.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import type { SessionStoreState } from "#renderer/store/session/state.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { WorkspaceLimitActions } from "../../components/WorkspaceLimitActions.js";
import type { WaitingRowsChannel } from "../../queue/waiting-rows.js";
import type { SystemMessageContent } from "../content.js";

/** Only the most recent failed lead can be sent again. The service checks it inside the write. */
export function TurnRetry({
  retry,
  session,
  waiting,
}: {
  readonly retry: NonNullable<SystemMessageContent["retry"]>;
  readonly session: SessionStore;
  readonly waiting: WaitingRowsChannel;
}): React.JSX.Element | null {
  const bridge = usePlatformBridge();
  const locked = useConversationLock() !== undefined;
  const lock = useLatestRef(locked);
  const { turn, cause } = retry;
  const { runId } = turn;
  const queue = useSyncExternalStore(waiting.subscribe, waiting.retryQueue);
  const [failure, setFailure] = useState<string>();
  const [accepted, setAccepted] = useState(false);
  const current = (state: SessionStoreState): boolean => {
    const runs = state.partitions.run;
    const held = runs[runId];
    return (
      state.initialized &&
      !state.isReplaying &&
      !state.degradedCause &&
      held?.state === "failed" &&
      !held.runFacts?.isRewound &&
      held.body?.["parentRunId"] === undefined &&
      !Object.values(runs).some(
        (run) =>
          run.id > runId &&
          run.body?.["parentRunId"] === undefined &&
          run.body?.["agentId"] !== undefined &&
          !(run.state === "failed" && run.body["previousState"] === "starting"),
      )
    );
  };
  const canRetry = useSessionStore(session, current);
  if (!canRetry || !queue || accepted) return null;
  const busy = locked || queue.pendingItemIds.has(runId);
  const send = (speed?: string): void => {
    setFailure(undefined);
    void queue
      .actOnItem(runId, async () => {
        const input = await readTurnInput(bridge, session, turn);
        if (lock.current) return;
        if (!input || !current(session.snapshot()) || waiting.retryQueue() === undefined) {
          setFailure("This turn can no longer be retried.");
          return;
        }
        unwrapDaemonReply(
          await callDaemon(bridge, "agent.queueItem.create", {
            sessionId: heldIdAsWireId<SessionId>(session.sessionId),
            clientIdempotencyKey: runId,
            retryTurn: turn,
            content: input.words,
            ...input.sent.extras,
            ...(speed === undefined ? {} : { outputSpeedForTurn: speed }),
          }),
        );
        setAccepted(true);
      })
      .catch((error: unknown) =>
        setFailure(refusedActWords("retry the turn", coerceToRefusal(error, "turn-retry"))),
      );
  };
  return (
    <>
      {" · "}
      <TryAgainButton
        disabled={busy}
        onPress={() =>
          send(cause.cause === "flexCapacityUnavailable" ? cause.outputSpeed : undefined)
        }
      />
      {cause.cause === "flexCapacityUnavailable" ? (
        <>
          {" · "}
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={busy}
            onClick={() => send(cause.standardOutputSpeed)}
          >
            Use standard
          </button>
        </>
      ) : null}
      {cause.cause === "planAllowanceExhausted" || cause.cause === "workspaceCreditsDepleted" ? (
        <WorkspaceLimitActions cause={cause} />
      ) : null}
      {failure === undefined ? null : (
        <AnnouncedLine element="span" words={failure} politeness="assertive" />
      )}
    </>
  );
}
