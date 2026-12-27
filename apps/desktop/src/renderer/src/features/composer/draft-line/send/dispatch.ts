import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
// The one wire call a resolved send makes, and how its reply settles. The call is supplied by
// the caller, so this module reaches no bridge and a rejected call propagates.

import type {
  AgentQueueItemCreateRequest,
  AgentQueueItemCreateResponse,
} from "@ai-sidekicks/contracts/run/queue";

import {
  callDaemon,
  unwrapDaemonReply,
  type DaemonReply,
} from "#renderer/services/daemon/reply.js";
import type { UnansweredSend } from "#renderer/store/session/sent-messages.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { ComposerMessageOutcome } from "./resolutions.js";

/** The daemon call a send makes, supplied by whoever holds the wire. */
export interface ComposerSendCalls {
  directory?(): SessionDirectoryState;
  queueCreate(request: AgentQueueItemCreateRequest): Promise<AgentQueueItemCreateResponse>;
}

/**
 * Dispatch one message, answering the queue item the service made of it, which the message's
 * row in the transcript settles under.
 */
export async function dispatchQueuedMessage(
  calls: ComposerSendCalls,
  request: AgentQueueItemCreateRequest,
): Promise<ComposerMessageOutcome> {
  const created = await calls.queueCreate(request);
  return { status: "sent", queueItemId: created.queueItemId };
}

/** Check each original press, including addressed messages, without replaying any of them. */
export async function readSendReceipts(
  bridge: PlatformBridge,
  unanswered: readonly UnansweredSend[],
): Promise<DaemonReply<ReadonlyMap<string, string>>> {
  const confirmed = new Map<string, string>();
  for (const { request } of unanswered) {
    const reply = await callDaemon(
      bridge,
      "agent.queueItem.receipt",
      "childHandle" in request ? { kind: "steer", request } : { kind: "message", request },
    );
    if (reply.status === "refused") return reply;
    if (reply.value.queueItemId !== null) {
      confirmed.set(request.clientIdempotencyKey, reply.value.queueItemId);
    }
  }
  return { status: "served", value: confirmed };
}

/** The send call over the daemon; a refused send rejects with the daemon's refusal. */
export function sendCallsOver(bridge: PlatformBridge): ComposerSendCalls {
  return {
    directory: () => sessionDirectoryFeeds.stateOf(sessionDirectoryFeedFor(bridge)),
    queueCreate: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "agent.queueItem.create", request)),
  };
}
