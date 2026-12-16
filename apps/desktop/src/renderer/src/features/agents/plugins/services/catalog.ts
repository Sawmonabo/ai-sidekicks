import type { PluginCatalogEntry, PluginCatalogListResponse } from "@ai-sidekicks/contracts/plugin";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** Read the catalog for this opening only. Searching it never starts another provider command. */
export async function readPluginCatalog(
  bridge: PlatformBridge,
  provider: ProviderId,
  signal: AbortSignal,
): Promise<DaemonReply<PluginCatalogListResponse>> {
  const plugins: PluginCatalogEntry[] = [];
  let cursor: string | undefined;
  for (;;) {
    const page: DaemonReply<PluginCatalogListResponse> = await callDaemon(
      bridge,
      "plugin.catalog.list",
      { provider, ...(cursor === undefined ? {} : { cursor }) },
      { signal },
    );
    if (page.status === "refused") return page;
    for (const plugin of page.value.plugins) plugins.push(plugin);
    cursor = page.value.nextCursor;
    if (cursor === undefined) {
      return { status: "served", value: { plugins, marketplaces: page.value.marketplaces } };
    }
  }
}
