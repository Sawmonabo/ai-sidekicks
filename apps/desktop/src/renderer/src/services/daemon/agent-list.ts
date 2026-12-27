// A session's agents, read off `agent.subscribe`: its acknowledgment carries the whole list, and
// each later message is one agent as it now stands; only the acknowledgment carries the
// subscription's id. A re-open the daemon refuses is handed on as the list being lost, so no
// screen names an agent from a list that may be wrong. A stream that ends is opened again, and its
// acknowledgment restates the list.

import type {
  AgentSubscribeEntry,
  AgentSubscribeResponse,
} from "@ai-sidekicks/contracts/agent/methods";

import { AGENT_LIST_STREAM } from "#shared/daemon/streams.js";
import type { SessionAgentListFeed } from "#renderer/store/agents/list.js";
import { BridgeFeeds } from "./bridge-feeds.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openLatestFrame } from "./latest-frame.js";
import { RealClock } from "#renderer/lib/clock.js";

/** All views of a session on this bridge share its list stream. */
export const agentListFeedFor: typeof agentListFeedOver = new BridgeFeeds(agentListFeedOver)
  .feedFor;

function agentListFeedOver(bridge: PlatformBridge): SessionAgentListFeed {
  const clock = new RealClock();
  return (sessionId, onFrame) =>
    openLatestFrame(bridge, clock, AGENT_LIST_STREAM, { sessionId }, (reply) => {
      if (reply.status === "refused") {
        onFrame({ kind: "lost", refusal: reply.refusal, retryStanding: reply.retryStanding });
        return;
      }
      // Only this stream's opening reply is a complete list. Later frames are deltas.
      const delivery = reply.value as AgentSubscribeResponse | AgentSubscribeEntry;
      onFrame(
        "subscriptionId" in delivery
          ? { kind: "list", agents: delivery.agents }
          : { kind: "agent", agent: delivery },
      );
    });
}
