import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
// The one wire call a resolved send makes, and how its reply settles. The call is supplied by
// the caller, so this module reaches no bridge and a rejected call propagates.

import type {
  AgentQueueItemCreateRequest,
  AgentQueueItemCreateResponse,
} from "@ai-sidekicks/contracts/run/queue";

import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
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

/** The send call over the daemon; a refused send rejects with the daemon's refusal. */
export function sendCallsOver(bridge: PlatformBridge): ComposerSendCalls {
  return {
    directory: () => sessionDirectoryFeeds.stateOf(sessionDirectoryFeedFor(bridge)),
    queueCreate: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "agent.queueItem.create", request)),
  };
}
