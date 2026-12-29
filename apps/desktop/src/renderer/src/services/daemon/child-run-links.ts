// The session's agent tree read off `agent.childRunLink.list`: every child run and provider helper
// with its head, counts and refused creates. The Agents pane, composer and transcript share a
// push-driven read. A refusal fails that read. The caller's clock drives the debounce.

import type {
  AgentChildRunLinkListRequest,
  AgentChildRunLinkListResponse,
} from "@ai-sidekicks/contracts/orchestration";

import type { SessionEventType } from "@ai-sidekicks/contracts/event/registry";
import {
  RUN_STATE_EVENT_TYPES,
  USAGE_RECEIPT_EVENT_TYPES,
} from "@ai-sidekicks/contracts/transcript/operations";

import type { Clock } from "#renderer/lib/clock.js";
import { sessionAgentLists } from "#renderer/store/agents/list.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { agentListFeedFor } from "./agent-list.js";
import { callDaemon, unwrapDaemonReply } from "./reply.js";
import { RUN_QUEUE_STREAM_CARRIED_KINDS } from "./session/event/stream-kinds.js";
import { heldIdAsWireId } from "./wire/identifiers.js";

/**
 * Reads the session's child-run tree, its counts and its refused creates over `bridge`, stopping
 * when `signal` aborts; a refusal rejects.
 */
export type ReadChildRunLinks = (
  bridge: PlatformBridge,
  request: AgentChildRunLinkListRequest,
  signal: AbortSignal,
) => Promise<AgentChildRunLinkListResponse>;

/** The child-run links read. */
export type ChildRunLinksRead = PushDrivenRead<AgentChildRunLinkListResponse>;

/**
 * Read one session's child-run tree over `bridge`, stopping when `signal` aborts. Throws a
 * `RefusalError` carrying the daemon's refusal, or the app's own when the reply is unreadable.
 */
export async function readChildRunLinks(
  bridge: PlatformBridge,
  request: AgentChildRunLinkListRequest,
  signal: AbortSignal,
): Promise<AgentChildRunLinkListResponse> {
  return unwrapDaemonReply(
    await callDaemon(bridge, "agent.childRunLink.list", request, { signal }),
  );
}

/**
 * The session's child links and refusal fold, refreshed by the event kinds that move it.
 * A burst of queued children costs one read: the shared scheduler coalesces them.
 */
export function createChildRunLinks(
  bridge: PlatformBridge,
  sessionStore: SessionStore,
  clock: Clock,
  readLinks: ReadChildRunLinks,
): ChildRunLinksRead {
  let interruptedTurns: AgentChildRunLinkListResponse["interruptedTurns"] = [];
  return new PushDrivenRead<AgentChildRunLinkListResponse>({
    clock,
    origin: CHILD_RUN_LINKS_ORIGIN,
    // Join the transcript's opening read. Later changes still coalesce across all views.
    immediateInitialSubscribe: true,
    shouldRetryFailedReads: true,
    read: async (signal) => {
      const links = await readLinks(
        bridge,
        { sessionId: heldIdAsWireId(sessionStore.sessionId) },
        signal,
      );
      if (!signal.aborted) {
        for (const child of links.children) {
          sessionStore.hueAllocator.admit(child.kind === "run" ? child.agentId : child.childHandle);
        }
      }
      // Keep the transcript's labels stable across changes to usage and tool activity.
      if (
        interruptedTurns.length === links.interruptedTurns.length &&
        interruptedTurns.every(
          ({ rowId, live }, index) =>
            rowId === links.interruptedTurns[index]?.rowId &&
            live === links.interruptedTurns[index]?.live,
        )
      ) {
        return { ...links, interruptedTurns };
      }
      if (!signal.aborted) interruptedTurns = links.interruptedTurns;
      return links;
    },
    subscribe: (onChangeSignal) => {
      const releaseEvents = subscribeToSessionEventKinds(
        sessionStore,
        CHILD_RUN_LINK_EVENT_KINDS,
        onChangeSignal,
      );
      try {
        // A pending provider change can disable Steer before a switch event is written.
        const releaseAgents = sessionAgentLists.watch(
          agentListFeedFor(bridge),
          heldIdAsWireId(sessionStore.sessionId),
          onChangeSignal,
        );
        return () => {
          releaseEvents();
          releaseAgents();
        };
      } catch (failure) {
        releaseEvents();
        throw failure;
      }
    },
  });
}

/** Events that can change an interrupted turn’s live count in the feed and in Find. */
export const CHILD_RUN_LIFECYCLE_EVENTS: readonly SessionEventType[] = [
  ...RUN_STATE_EVENT_TYPES,
  // An interrupted child can gain or lose its pending opening without a state change.
  ...RUN_QUEUE_STREAM_CARRIED_KINDS,
  "agent.run.parentCorrected",
  "agent.subagent.started",
  "agent.subagent.completed",
  "agent.subagent.stopped",
  "session.damagedEvents.skipped",
];

/**
 * The kinds that move the session's child links: every run state change (a child queued, started,
 * waiting, finished), a provider's helper starting, ending or moving to or from the background,
 * and `agent.run.rejected`, the only record of a refused create (no link row is left).
 */
const CHILD_RUN_LINK_EVENT_KINDS: readonly SessionEventType[] = [
  ...CHILD_RUN_LIFECYCLE_EVENTS,
  "agent.toolCall.invoked",
  "agent.toolCall.completed",
  "agent.toolCall.failed",
  "agent.run.effortReported",
  "agent.turn.completed",
  "agent.turn.interrupted",
  "agent.turn.rerouted",
  "session.exchange.ended",
  ...USAGE_RECEIPT_EVENT_TYPES,
  "usage.contextWindow.updated",
  "session.context.compacted",
  "agent.subagent.progress",
  "agent.subagent.backgrounded",
  "agent.subagent.foregrounded",
  "agent.run.rejected",
  "agent.providerBinding.changed",
  "agent.providerBinding.changeFailed",
];

/** Names the child-run links read in a refusal. */
const CHILD_RUN_LINKS_ORIGIN = "child-run-links";
