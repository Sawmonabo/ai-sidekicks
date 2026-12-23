import { createContext, useCallback, useContext, useState } from "react";
import type { PluginReadResponse } from "@ai-sidekicks/contracts/plugin";

import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { carriedCounts, type ListedPlugin } from "../catalog.js";

/** One observer for the rows of a provider that lists plugins without their contents. */
export function observePluginRows(ahead = false): ObserveRow {
  const readers = new WeakMap<Element, Visibility>();
  let observer: IntersectionObserver | undefined;
  return (row, publish) => {
    const owner = row.ownerDocument.defaultView;
    if (!owner) throw new Error("A plugin row needs its window.");
    observer ??= new owner.IntersectionObserver(
      (entries) => {
        for (const entry of entries)
          readers.get(entry.target)?.(entry.isIntersecting, entry.boundingClientRect);
      },
      { root: row.closest(".meridian-plugins__scroll"), rootMargin: ahead ? "25% 0px" : "0px" },
    );
    readers.set(row, publish);
    const current = observer;
    current.observe(row);
    return () => {
      readers.delete(row);
      current.unobserve(row);
    };
  };
}
type Visibility = (visible: boolean, bounds: DOMRectReadOnly) => void;

type ObserveRow = (row: HTMLElement, publish: Visibility) => () => void;

/** The catalog observing the rows it has mounted. */
export const PluginVisibility: React.Context<ObserveRow | undefined> = createContext<
  ObserveRow | undefined
>(undefined);

/** Page reads start ahead of the visible rows. Detail reads wait for the row itself. */
export const PageVisibility: React.Context<ObserveRow | undefined> = createContext<
  ObserveRow | undefined
>(undefined);

/** A visible row and its disclosure share the same inventory request. */
export function usePluginDetails(
  plugin: ListedPlugin,
  revision: number,
  opened: boolean,
): {
  readonly observe: React.RefCallback<HTMLLIElement> | undefined;
  readonly counts: string;
  readonly details: ReturnType<typeof useDaemonRead<PluginReadResponse>>;
} {
  const bridge = usePlatformBridge();
  const { provider, id, carries } = plugin;
  const watch = useContext(PluginVisibility);
  const [visible, setVisible] = useState(false);
  const observe = useCallback(
    (row: HTMLLIElement | null) => {
      if (row && watch) return watch(row, setVisible);
    },
    [watch],
  );
  const read = useCallback(
    (signal: AbortSignal) => callDaemon(bridge, "plugin.read", { provider, id }, { signal }),
    [bridge, provider, id],
  );
  const needsCounts = carries === undefined && !plugin.loadError;
  const details = useDaemonRead(opened || (needsCounts && visible) ? read : undefined, revision);
  const items = details.reply?.status === "served" ? details.reply.value.items : undefined;
  const counts = carriedCounts(
    carries ??
      (items && {
        agents: items.agents.length,
        skills: items.skills.length,
        mcpServers: items.mcpServers.length,
        hooks: items.hooks.length,
      }),
  );
  return {
    observe: needsCounts ? observe : undefined,
    counts: !opened && details.reply?.status === "refused" ? "Couldn't load contents" : counts,
    details,
  };
}
