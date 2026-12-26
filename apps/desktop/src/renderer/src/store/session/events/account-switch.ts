// A current-account move lands before its first paid request. A later refusal replaces only
// its notice. Mark the landing itself so releasing the failure row cannot bring the notice back.

import {
  AGENT_PROVIDER_BINDING_CHANGED_EVENT,
  AGENT_PROVIDER_BINDING_CHANGE_FAILED_EVENT,
} from "@ai-sidekicks/contracts/agent/provider-binding";

import { payloadNamesSession } from "#renderer/lib/wire/session-attribution.js";
import { readWireString } from "#renderer/lib/wire/strings.js";
import { payloadOf, type ProjectedSessionEvent } from "../entities/vocabulary.js";
import type { SessionStoreState } from "../state.js";

/** A landing which a later first-request refusal can still remove from the transcript. */
export function showsAccountMove(event: ProjectedSessionEvent): boolean {
  const change = payloadOf(event, AGENT_PROVIDER_BINDING_CHANGED_EVENT);
  return (
    !event.isAccountMoveOmitted &&
    change?.source === "currentAccount" &&
    payloadNamesSession(event.payload, event.sessionId) &&
    readWireString(change.agentId) !== undefined &&
    readWireString(change.switchId) !== undefined
  );
}

/** A switch failure on its own session's stream. */
export function isSwitchFailure(event: ProjectedSessionEvent): boolean {
  return (
    event.kind === AGENT_PROVIDER_BINDING_CHANGE_FAILED_EVENT &&
    payloadNamesSession(event.payload, event.sessionId)
  );
}

/** Only a missed event after a retained landing and before the snapshot can hide its refusal. */
export function accountMovesBeforeGap(
  state: SessionStoreState,
  snapshot: readonly ProjectedSessionEvent[],
): readonly ProjectedSessionEvent[] {
  const first = snapshot[0];
  if (first === undefined) return [];
  const missedThrough = first.sequence - 1;
  const lastGap = state.gaps.findLast((gap) => gap.fromSequence <= missedThrough);
  const lastMissed =
    state.cursor < missedThrough
      ? missedThrough
      : Math.min(missedThrough, lastGap?.toSequence ?? -1);
  if (lastMissed <= 0) return [];
  const candidates = state.transcript.filter(
    (row) => row.sequence < lastMissed && showsAccountMove(row),
  );
  return markOmittedAccountMoves(candidates, snapshot).filter(showsAccountMove);
}

/**
 * Renew only the event objects whose notice disappeared. A snapshot after a missed stretch
 * can also carry the ids of retained landings the daemon no longer projects.
 */
export function markOmittedAccountMoves(
  held: readonly ProjectedSessionEvent[],
  events: readonly ProjectedSessionEvent[],
  omittedIds?: ReadonlySet<string>,
): readonly ProjectedSessionEvent[] {
  if (omittedIds === undefined && !events.some(isSwitchFailure)) return held;
  const failures = events.filter(isSwitchFailure);
  let marked: ProjectedSessionEvent[] | undefined;
  held.forEach((row, index) => {
    if (!showsAccountMove(row)) return;
    const change = payloadOf(row, AGENT_PROVIDER_BINDING_CHANGED_EVENT)!;
    if (
      omittedIds?.has(row.id) ||
      failures.some((event) => {
        const failure = payloadOf(event, AGENT_PROVIDER_BINDING_CHANGE_FAILED_EVENT)!;
        return (
          row.sequence < event.sequence &&
          row.sessionId === event.sessionId &&
          change.agentId === failure.agentId &&
          change.switchId === failure.switchId
        );
      })
    ) {
      marked ??= [...held];
      marked[index] = { ...row, isAccountMoveOmitted: true };
    }
  });
  return marked ?? held;
}
