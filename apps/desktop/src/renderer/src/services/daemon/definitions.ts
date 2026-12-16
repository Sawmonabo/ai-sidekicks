import { AGENT_DEFINITION_STREAM } from "#shared/daemon/streams.js";
import type { AgentDefinitionFeed } from "#renderer/store/agents/definitions.js";
import { BridgeFeeds } from "./bridge-feeds.js";
import { followCatalog } from "./catalog.js";
import { callDaemon } from "./reply.js";

/** Saved agents and usage by id, live while any chooser or library is open. */
export const agentDefinitionFeedFor: BridgeFeeds<AgentDefinitionFeed>["feedFor"] =
  new BridgeFeeds<AgentDefinitionFeed>(
    (bridge) => (onFrame) =>
      followCatalog(
        bridge,
        AGENT_DEFINITION_STREAM,
        (signal) => callDaemon(bridge, "agent.definition.list", {}, { signal }),
        (list) => onFrame({ status: "served", ...list }),
        (refusal, retryStanding) => onFrame({ retryStanding, status: "failed", refusal }),
      ),
  ).feedFor;
