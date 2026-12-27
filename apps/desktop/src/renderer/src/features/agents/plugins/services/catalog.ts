import type {
  PluginCatalogListResponse,
  PluginInstalledListResponse,
} from "@ai-sidekicks/contracts/plugin";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import { refuse } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import {
  callDaemon,
  DAEMON_REPLY_REFUSAL_ORIGIN,
  type DaemonReply,
} from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** A short stretch of cards. Tall windows request several stretches at once. */
export const PLUGINS_PER_PAGE = 8;

/** Even when one list fails, show the other and identify the failed read. */
export interface Listing {
  readonly first: PluginCatalogListResponse | undefined;
  readonly catalogFailure: ExtendedRefusal | undefined;
  readonly installedFailure: ExtendedRefusal | undefined;
}

/** Read the terminal first, so every page uses the same installation state. */
export async function readListing(
  bridge: PlatformBridge,
  provider: ProviderId,
  signal: AbortSignal,
  forceRefetch: boolean,
): Promise<DaemonReply<Listing>> {
  const installed = await callDaemon(
    bridge,
    "plugin.installed.list",
    { provider, limit: PLUGINS_PER_PAGE },
    { signal },
  );
  const catalog = await callDaemon(
    bridge,
    "plugin.catalog.list",
    { provider, limit: PLUGINS_PER_PAGE, ...(forceRefetch && { forceRefetch: true }) },
    { signal },
  );
  const fallback = installed.status === "served" ? installedPage(installed.value) : installed;
  return {
    status: "served",
    value: {
      first:
        catalog.status === "served"
          ? catalog.value
          : fallback.status === "served"
            ? fallback.value
            : undefined,
      catalogFailure: catalog.status === "refused" ? catalog.refusal : undefined,
      installedFailure: fallback.status === "refused" ? fallback.refusal : undefined,
    },
  };
}

/** Apply a query to the same listing, even on the installed-only fallback. */
export async function readPluginCatalog(
  bridge: PlatformBridge,
  provider: ProviderId,
  query: string,
  offset: number,
  signal: AbortSignal,
  listing: Listing,
): Promise<DaemonReply<PluginCatalogListResponse>> {
  const page = { provider, offset, limit: PLUGINS_PER_PAGE, ...(query && { query }) };
  let result: DaemonReply<PluginCatalogListResponse>;
  if (listing.catalogFailure) {
    const installed = await callDaemon(
      bridge,
      "plugin.installed.list",
      { ...page, reuse: true },
      { signal },
    );
    if (installed.status === "refused") return installed;
    result = installedPage(installed.value);
  } else {
    result = await callDaemon(bridge, "plugin.catalog.list", page, { signal });
  }
  if (result.status === "refused") return result;
  if (result.value.terminal !== listing.first?.terminal)
    return {
      status: "refused",
      refusal: refuse(
        DAEMON_REPLY_REFUSAL_ORIGIN,
        "reply-unreadable",
        "The terminal installation changed. Refresh the catalog.",
      ),
    };
  return result;
}

function installedPage({
  plugins,
  total,
  terminal,
}: PluginInstalledListResponse): DaemonReply<PluginCatalogListResponse> {
  if (!terminal)
    return {
      status: "refused",
      refusal: refuse(
        DAEMON_REPLY_REFUSAL_ORIGIN,
        "reply-unreadable",
        "The terminal installation could not be identified. Refresh the catalog.",
      ),
    };
  return {
    status: "served",
    value: {
      terminal,
      plugins: plugins.map((row) => ({ ...row, section: "catalog" })),
      total,
      marketplaces: [],
      marketplaceTotal: 0,
      sharedWithMeTotal: 0,
      workspaceTotal: 0,
    },
  };
}
