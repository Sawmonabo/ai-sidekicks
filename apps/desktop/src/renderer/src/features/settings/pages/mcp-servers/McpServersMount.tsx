import { useMemo, type ReactNode } from "react";

import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useSettingsProjects } from "../../hooks/useSettingsProjects.js";
import { McpServersPage, type McpServerOperations } from "./McpServersPage.js";

/** The MCP servers page, its verbs answered by the daemon this window's bridge reaches. */
export function McpServersMount(): ReactNode {
  const bridge = usePlatformBridge();
  const operations = useMemo(() => mcpServerOperationsOver(bridge), [bridge]);
  const { projects, sessionDirectory } = useSettingsProjects(bridge);
  return (
    <McpServersPage
      bridge={bridge}
      operations={operations}
      sessionDirectory={sessionDirectory}
      projects={projects}
    />
  );
}

/**
 * The verbs the body drives, over one bridge. A refused reply rejects with the daemon's
 * refusal, which the body's read and its mutation outcome both carry verbatim; a registry search
 * answers its refusal instead, as the search's own state.
 */
function mcpServerOperationsOver(bridge: PlatformBridge): McpServerOperations {
  return {
    sendEnabled: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "mcp.server.enabled.update", request)),
    sendToolOverride: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "mcp.toolOverride.update", request)),
    sendClearToolOverride: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "mcp.toolOverride.clear", request)),
    sendSignIn: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "mcp.server.signIn", request)),
    sendSignOut: async (request) => {
      unwrapDaemonReply(await callDaemon(bridge, "mcp.server.signOut", request));
    },
    sendUpsert: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "mcp.server.upsert", request)),
    sendDelete: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "mcp.server.delete", request)),
    sendReconnect: async (request) =>
      unwrapDaemonReply(await callDaemon(bridge, "mcp.server.reconnect", request)),
    searchRegistry: async (request, signal) =>
      await callDaemon(bridge, "mcp.registry.search", request, { signal }),
  };
}
