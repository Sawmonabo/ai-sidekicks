import { useLayoutEffect } from "react";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { PluginCatalogListResponse } from "@ai-sidekicks/contracts/plugin";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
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
  readonly page: PluginCatalogListResponse | undefined;
  readonly reply: DaemonReply<PluginCatalogListResponse> | undefined;
  readonly retry: (() => void) | undefined;
} {
  const bridge = usePlatformBridge();
  const key = structuralKey([
    provider,
    search,
    String(offset),
    listing?.first?.terminal ?? "",
    String(Boolean(listing?.catalogFailure)),
  ]);
  const { value, publish } = useSubjectScopedState<PluginCatalogListResponse | undefined>(
    bridge,
    key,
    () => undefined,
  );
  const { reply, retry } = useDaemonRead<PluginCatalogListResponse>(
    listing?.first
      ? (signal) => readPluginCatalog(bridge, provider, search, offset, signal, listing)
      : undefined,
    listing,
    { subject: bridge, key },
  );
  // Preserve form controls on a refused refresh. Only a fresh page authorizes submission.
  const page = reply?.status === "served" ? reply.value : undefined;
  useLayoutEffect(() => {
    if (page) publish(page);
  }, [page, publish]);
  return { reply, retry, page: page ?? value };
}
