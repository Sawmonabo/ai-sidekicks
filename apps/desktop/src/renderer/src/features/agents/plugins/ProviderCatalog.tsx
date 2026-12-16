import { memo, useCallback, useMemo } from "react";
import type { PluginSection, PluginSummary } from "@ai-sidekicks/contracts/plugin";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { listedPlugins } from "./catalog.js";
import { PluginRefusal } from "./components/PluginRefusal.js";
import { PluginRow } from "./PluginRow.js";
import { usePluginList } from "./hooks/usePluginList.js";
import { MarketplaceList } from "./marketplaces/MarketplaceList.js";
import { readPluginCatalog } from "./services/catalog.js";

const groups = {
  catalog: "",
  workspace: "Workspace",
  sharedWithMe: "Shared with me",
} satisfies Record<PluginSection, string>;

interface ProviderCatalogProps {
  readonly provider: ProviderId;
  readonly name: string;
  readonly search: string;
  readonly revision: number;
}

/** Keep earlier rows while typing. A failed catalog still leaves its installed plugins available. */
export const ProviderCatalog: React.NamedExoticComponent<ProviderCatalogProps> = memo(
  function ProviderCatalog({
    provider,
    name,
    search,
    revision,
  }: ProviderCatalogProps): React.JSX.Element {
    const bridge = usePlatformBridge();
    const clock = useClock();
    const announce = useAnnounce();
    const readCatalog = useCallback(
      (signal: AbortSignal) => readPluginCatalog(bridge, provider, signal),
      [bridge, provider],
    );
    const { reply, retry } = useDaemonRead(readCatalog, revision);
    const { state, read } = usePluginList(provider, (signal) =>
      callDaemon(bridge, "plugin.installed.list", { provider }, { signal }),
    );
    // Use a successful change at once while the terminal list is being refreshed.
    const changes = useSubjectScopedState<ReadonlyMap<string, PluginSummary | undefined>>(
      state,
      undefined,
      () => new Map(),
    );
    const rows = useMemo(
      () =>
        listedPlugins(
          reply?.status === "served" ? reply.value.plugins : [],
          state.kind === "loaded" ? state.value.plugins : undefined,
          changes.value,
        ),
      [reply, state, changes.value],
    );
    const matches = rows.filter(
      (row) =>
        !search ||
        [row.displayName, row.name, row.description, row.marketplace].some((word) =>
          word.toLocaleLowerCase().includes(search),
        ),
    );
    const refreshInstalled = (): void => read.refresh("user-request");
    return (
      <section className="meridian-plugins__catalog" aria-label={name}>
        <h2>{name}</h2>
        {reply === undefined || state.kind === "not-loaded" ? (
          <LoadingNotice clock={clock} title={`Loading ${name} plugins…`} />
        ) : null}
        {reply?.status === "refused" && <PluginRefusal refusal={reply.refusal} retry={retry} />}
        {state.kind === "failed" && (
          <PluginRefusal refusal={state.refusal} retry={refreshInstalled} />
        )}
        {reply?.status === "served" && (
          <MarketplaceList
            provider={provider}
            marketplaces={reply.value.marketplaces}
            onRemoved={() => {
              retry();
              refreshInstalled();
            }}
          />
        )}
        {matches.length === 0 && reply?.status === "served" && state.kind === "loaded" && (
          <p className="meridian-plugins__note">
            {search ? "Nothing in this catalog matches." : "No plugins in this catalog."}
          </p>
        )}
        <StandingContent isOpening={!reply || state.kind === "not-loaded"}>
          {Object.entries(groups).map(([section, label]) => {
            const plugins = matches.filter((plugin) => plugin.section === section);
            if (!plugins.length) return null;
            return (
              <div key={section}>
                {label && <h3>{label}</h3>}
                <ul className="meridian-plugins__rows">
                  {plugins.map((plugin) => (
                    <PluginRow
                      key={plugin.id}
                      plugin={plugin}
                      onChanged={(result) => {
                        if (result === undefined)
                          announce(`Removed ${plugin.displayName}`, "polite");
                        else if (!plugin.installed)
                          announce(`Installed ${plugin.displayName}`, "polite");
                        changes.publish((previous) => new Map(previous).set(plugin.id, result));
                        refreshInstalled();
                      }}
                    />
                  ))}
                </ul>
              </div>
            );
          })}
        </StandingContent>
      </section>
    );
  },
);
