import { USAGE_RECEIPT_EVENT_TYPES } from "@ai-sidekicks/contracts/transcript/operations";
import type { SessionEventType } from "@ai-sidekicks/contracts/event/registry";
import { StreamedText } from "#renderer/store/session/apply/streamed-rows.js";
import { payloadOf } from "#renderer/store/session/entities/vocabulary.js";
import type { SessionStoreState } from "#renderer/store/session/state.js";

/**
 * Show the visible prompt immediately only when we can follow it to the live
 * turn. The daemon can still return the real draft for a detached window.
 */
export function unfinishedPrompt(
  state: SessionStoreState,
  runId: string,
): { words: string } | undefined {
  if (
    !state.initialized ||
    state.isReplaying ||
    state.degradedCause !== undefined ||
    state.gaps.length > 0 ||
    state.transcriptTail.following !== "live"
  )
    return undefined;
  let started = false;
  let item: string | undefined;
  let thinking = false;
  for (let index = state.transcript.length - 1; index >= 0; index--) {
    const event = state.transcript[index]!;
    const owner = event.payload?.["runId"];
    if (owner !== undefined && owner !== runId) return undefined;
    if (event.kind === "user.message.sent") {
      const sent = payloadOf(event, event.kind);
      if (
        !started ||
        !item ||
        sent?.queueItemId !== item ||
        sent.runId !== runId ||
        !sent.deviceId ||
        sent.origin !== undefined ||
        sent.answersQuestionId !== undefined ||
        sent.planMessage !== undefined ||
        sent.cloudTask !== undefined ||
        !sent.message ||
        state.releasedStretches.some((gap) => gap.lastHeldSequenceBefore >= event.sequence)
      )
        return undefined;
      return { words: sent.message };
    }
    if (event.kind === "agent.turn.started" && owner === runId && !started) {
      started = true;
    } else if (event.kind === "agent.queueItem.admitted" && owner === runId && item === undefined) {
      item = payloadOf(event, event.kind)?.queueItemId;
    } else if (
      event.kind === "agent.thinking.updated" &&
      !thinking &&
      !started &&
      owner === runId &&
      event.content?.status === "available" &&
      event.content.body instanceof StreamedText &&
      !event.content.body.isComplete
    ) {
      thinking = true;
    } else if (!READINGS.has(event.kind)) {
      return undefined;
    }
  }
  return undefined;
}

// These events draw no completed work in the transcript.
const READINGS: ReadonlySet<string> = new Set<SessionEventType>([
  "agent.run.queued",
  "agent.run.starting",
  "agent.run.running",
  "agent.run.providerInitialized",
  "agent.run.effortReported",
  "session.providerStatus.reported",
  "session.activated",
  "session.renamed",
  "usage.contextWindow.updated",
  "usage.rateLimit.updated",
  ...USAGE_RECEIPT_EVENT_TYPES,
  "usage.apiRequest.retried",
]);
