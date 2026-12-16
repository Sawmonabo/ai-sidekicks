import type { AgentRunRecoveryStepsUnseenPayload } from "@ai-sidekicks/contracts/run/control";
import type { ProjectedSessionEvent } from "../../entities/vocabulary.js";

/** Apply a recovery range to rows already held. Later reads carry the service's own stamps. */
export function markUnseenSteps(
  held: readonly ProjectedSessionEvent[],
  event: ProjectedSessionEvent,
): readonly ProjectedSessionEvent[] {
  if (event.kind !== "agent.run.recoverySteps.unseen") {
    return held;
  }
  const { runId, fromSequence } = event.payload as unknown as AgentRunRecoveryStepsUnseenPayload;
  let marked: ProjectedSessionEvent[] | undefined;
  held.forEach((row, index) => {
    const stamp = row.runStamp;
    if (
      stamp !== undefined &&
      stamp.runId === runId &&
      row.sequence >= fromSequence &&
      row.sequence < event.sequence &&
      stamp.unseen?.fromSequence !== fromSequence
    ) {
      marked ??= [...held];
      marked[index] = { ...row, runStamp: { ...stamp, unseen: { fromSequence } } };
    }
  });
  return marked ?? held;
}
