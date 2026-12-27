import { useState } from "react";
import type { PluginCatalogListResponse } from "@ai-sidekicks/contracts/plugin";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { type Listing, readPluginCatalog } from "../services/catalog.js";

/** Refresh a page in place on focus. Search and page changes abandon the previous read. */
export function useCatalogPage(
  provider: ProviderId,
  search: string,
  offset: number,
  listing: Listing | undefined,
): {
  readonly reply: DaemonReply<PluginCatalogListResponse> | undefined;
  readonly retry: () => void;
} {
  const bridge = usePlatformBridge();
  const [attempt, setAttempt] = useState(0);
  const { value: reply } = useSubjectRead<
    DaemonReply<PluginCatalogListResponse>,
    DaemonReply<PluginCatalogListResponse> | undefined
  >(
    bridge,
    structuralKey([
      provider,
      search,
      String(offset),
      String(attempt),
      String(Boolean(listing?.first)),
      String(Boolean(listing?.catalogFailure)),
    ]),
    (_key, signal) =>
      listing?.first
        ? readPluginCatalog(bridge, provider, search, offset, signal, listing)
        : undefined,
    { unsettled: () => undefined, settled: (value) => value },
    listing,
  );
  return { reply, retry: () => setAttempt((current) => current + 1) };
}
