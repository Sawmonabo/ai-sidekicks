import type { PluginCatalogListResponse } from "@ai-sidekicks/contracts/plugin";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** A short stretch of cards. Tall windows request several stretches at once. */
export const PLUGINS_PER_PAGE = 8;

/** A query applies to the whole provider catalog, including pages outside the window. */
export function readPluginCatalog(
  bridge: PlatformBridge,
  provider: ProviderId,
  query: string,
  offset: number,
  signal: AbortSignal,
  forceRefetch = false,
): Promise<DaemonReply<PluginCatalogListResponse>> {
  return callDaemon(
    bridge,
    "plugin.catalog.list",
    {
      provider,
      offset,
      limit: PLUGINS_PER_PAGE,
      ...(query && { query }),
      ...(forceRefetch && { forceRefetch: true }),
    },
    { signal },
  );
}
