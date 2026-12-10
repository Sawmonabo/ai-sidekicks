// Stopping every agent a session dispatched: one `agent.childRun.stopAll`, which the daemon answers
// by walking its own index of the tree and stopping each live child at every depth, one stop per
// id, each with its own outcome. The renderer never walks the tree for it.

import type {
  AgentChildRunStopAllRequest,
  AgentChildRunStopAllResponse,
} from "@ai-sidekicks/contracts/run/children";

import type { PlatformBridge } from "../platform/bridge.js";
import { callDaemon, unwrapDaemonReply } from "./reply.js";

/** Stops every agent the session dispatched over `bridge`; a refusal rejects. */
export type StopAllChildRuns = (
  bridge: PlatformBridge,
  request: AgentChildRunStopAllRequest,
) => Promise<AgentChildRunStopAllResponse>;

/**
 * Stop every agent the session dispatched, at every depth, over `bridge`. Throws a `RefusalError`
 * carrying the daemon's refusal, or the app's own when the reply is unreadable.
 */
export async function stopAllChildRuns(
  bridge: PlatformBridge,
  request: AgentChildRunStopAllRequest,
): Promise<AgentChildRunStopAllResponse> {
  return unwrapDaemonReply(await callDaemon(bridge, "agent.childRun.stopAll", request));
}
