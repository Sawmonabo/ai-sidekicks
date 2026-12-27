import { useLayoutEffect } from "react";
import type { SessionEventType } from "@ai-sidekicks/contracts/event/registry";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { ProjectedSessionEvent } from "#renderer/store/session/entities/vocabulary.js";
import type { SessionStore } from "#renderer/store/session/store.js";

/** Use the admitted events even while the person is looking at an older page. */
export function useProviderRetry(session: SessionStore, runId: string | undefined): boolean {
  const { value, publish } = useSubjectScopedState<boolean>(session, runId, () => false);
  useLayoutEffect(() => {
    if (runId === undefined) return;
    const update = (events: readonly ProjectedSessionEvent[], reset: boolean): void => {
      const last = events.findLast(
        (event) => event.payload?.["runId"] === runId && PROGRESS.has(event.kind),
      );
      if (last || reset) publish(last?.kind === "usage.apiRequest.retried");
    };
    const state = session.snapshot();
    if (state.transcriptTail.following === "live") update(state.transcript, true);
    return session.readable.subscribe((next, previous) => {
      if (
        next.lastAdmittedEvents !== previous.lastAdmittedEvents &&
        next.lastAdmittedEvents.length > 0
      ) {
        update(next.lastAdmittedEvents, false);
      } else if (
        next.windowPlacementCount !== previous.windowPlacementCount &&
        next.transcriptTail.following === "live"
      ) {
        update(next.transcript, true);
      }
    });
  }, [session, runId, publish]);
  return value;
}

const PROGRESS: ReadonlySet<string> = new Set<SessionEventType>([
  "usage.apiRequest.retried",
  "agent.turn.started",
  "agent.thinking.updated",
  "agent.message.sent",
  "agent.toolCall.invoked",
  "agent.turn.completed",
  "agent.turn.interrupted",
  "agent.turn.failed",
]);
