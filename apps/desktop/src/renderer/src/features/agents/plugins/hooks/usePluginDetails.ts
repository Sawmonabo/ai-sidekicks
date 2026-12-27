import { createContext, useCallback, useContext, useState } from "react";
import type { PluginReadResponse } from "@ai-sidekicks/contracts/plugin";

import type { ObserveRow } from "#renderer/hooks/useRowVisibility.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { carriedCounts, type ListedPlugin } from "../catalog.js";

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
  checking: boolean,
): {
  readonly observe: React.RefCallback<HTMLLIElement> | undefined;
  readonly counts: string;
  readonly details: ReturnType<typeof useDaemonRead<PluginReadResponse>>;
} {
  const bridge = usePlatformBridge();
  const { provider, revision: reviewed, id, carries } = plugin;
  const watch = useContext(PluginVisibility);
  const [visible, setVisible] = useState(false);
  const observe = useCallback(
    (row: HTMLLIElement | null) => {
      if (row && watch) return watch(row, setVisible);
    },
    [watch],
  );
  const read = useCallback(
    (signal: AbortSignal) =>
      callDaemon(bridge, "plugin.read", { provider, id, revision: reviewed }, { signal }),
    [bridge, provider, id, reviewed],
  );
  const needsCounts = carries === undefined && !plugin.loadError;
  const details = useDaemonRead(
    !checking && (opened || (needsCounts && visible)) ? read : undefined,
    revision,
  );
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
