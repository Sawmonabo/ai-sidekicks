import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
// The one wire call a resolved send makes, and how its reply settles. The call is supplied by
// the caller, so this module reaches no bridge and a rejected call propagates.

import type {
  AgentQueueItemCreateRequest,
  AgentQueueItemCreateResponse,
} from "@ai-sidekicks/contracts/run/queue";

import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import {
  callDaemon,
  unwrapDaemonReply,
  type DaemonCallOptions,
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

/** A refused lookup blocks replay without hiding another press's confirmed receipt. */
export async function readSendReceipts(
  bridge: PlatformBridge,
  unanswered: readonly UnansweredSend[],
  options?: DaemonCallOptions,
): Promise<{
  confirmed: ReadonlyMap<string, string>;
  refusal: ExtendedRefusal | undefined;
}> {
  const confirmed = new Map<string, string>();
  let refusal: ExtendedRefusal | undefined;
  for (const { request } of unanswered) {
    const reply = await callDaemon(
      bridge,
      "agent.queueItem.receipt",
      "childHandle" in request ? { kind: "steer", request } : { kind: "message", request },
      options,
    );
    if (reply.status === "refused") {
      refusal ??= reply.refusal;
      if (options?.signal?.aborted) break;
    } else if (reply.value.queueItemId !== null) {
      confirmed.set(request.clientIdempotencyKey, reply.value.queueItemId);
    }
  }
  return { confirmed, refusal };
}

/** The send call over the daemon; a refused send rejects with the daemon's refusal. */
export function sendCallsOver(bridge: PlatformBridge): ComposerSendCalls {
  const feed = sessionDirectoryFeedFor(bridge);
  return {
    directory: () => {
      const directory = sessionDirectoryFeeds.stateOf(feed);
      // A reconnect can leave the last complete list on screen while its replacement loads.
      return directory.status === "served" && !sessionDirectoryFeeds.isCurrent(feed, directory)
        ? { status: "reading" }
        : directory;
    },
    queueCreate: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "agent.queueItem.create", request)),
  };
}
