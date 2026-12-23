import { memo, useMemo, useState } from "react";
import type {
  PluginCatalogListResponse,
  PluginSection,
  PluginSummary,
} from "@ai-sidekicks/contracts/plugin";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useGenerationLatch } from "#renderer/hooks/useGenerationLatch.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { listedPlugins, type ListedPlugin, type PluginChangeReply } from "./catalog.js";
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
  readonly onRefresh: (provider: ProviderId) => void;
}

type CatalogReply = DaemonReply<PluginCatalogListResponse>;

/** Keep earlier rows while typing. A failed catalog still leaves its installed plugins available. */
export const ProviderCatalog: React.NamedExoticComponent<ProviderCatalogProps> = memo(
  function ProviderCatalog({
    provider,
    name,
    search,
    revision,
    onRefresh,
  }: ProviderCatalogProps): React.JSX.Element {
    const bridge = usePlatformBridge();
    const clock = useClock();
    const announce = useAnnounce();
    const { value: catalog } = useSubjectRead<
      CatalogReply,
      { reply: CatalogReply; revision: number } | undefined
    >(
      bridge,
      provider,
      (_key, signal) => readPluginCatalog(bridge, provider, signal),
      { unsettled: () => undefined, settled: (reply) => ({ reply, revision }) },
      revision,
    );
    const reply = catalog?.reply;
    const refreshing = catalog?.revision !== revision;
    const [marketplaceFailure, setMarketplaceFailure] = useState<ExtendedRefusal>();
    const [installRevision, setInstallRevision] = useState(0);
    const { state, read } = usePluginList(
      structuralKey([provider, String(revision), String(installRevision)]),
      (signal) => callDaemon(bridge, "plugin.installed.list", { provider }, { signal }),
    );
    // A failed refresh cannot undo a confirmed change or restore a stale catalog flag.
    const [installed, setInstalled] = useState<PluginSummary[]>();
    if (state.kind === "loaded" && state.value.plugins !== installed) {
      setInstalled(state.value.plugins);
    }
    const changes = useSubjectScopedState<ReadonlyMap<string, PluginSummary | undefined>>(
      installed ?? bridge,
      undefined,
      () => new Map(),
    );
    const submissions = useGenerationLatch();
    const [attempts, setAttempts] = useState<
      ReadonlyMap<string, { name: string; refusal?: ExtendedRefusal }>
    >(() => new Map());
    const rows = useMemo(
      () =>
        listedPlugins(
          reply?.status === "served" ? reply.value.plugins : [],
          installed,
          changes.value,
        ),
      [reply, installed, changes.value],
    );
    const matches = rows.filter(
      (row) =>
        !search ||
        [row.displayName, row.name, row.description, row.marketplace].some((word) =>
          word.toLocaleLowerCase().includes(search),
        ),
    );
    const refreshInstalled = (): void => read.refresh("user-request");
    function dismiss(id: string): void {
      setAttempts((previous) => {
        if (!previous.has(id)) return previous;
        const next = new Map(previous);
        next.delete(id);
        return next;
      });
    }
    async function submit(
      plugin: ListedPlugin,
      send: () => Promise<PluginChangeReply>,
    ): Promise<boolean> {
      const claim = submissions.claim(bridge, plugin.id);
      if (!claim) return false;
      setAttempts((previous) => new Map(previous).set(plugin.id, { name: plugin.displayName }));
      try {
        const result = await send();
        return claim.settle(() => settle(plugin, result)) && result.status === "served";
      } finally {
        claim.release();
      }
    }
    function settle(plugin: ListedPlugin, result: PluginChangeReply): void {
      // The provider may already have changed the terminal before an account refresh failed.
      if (result.status === "refused") {
        setAttempts((previous) =>
          new Map(previous).set(plugin.id, { name: plugin.displayName, refusal: result.refusal }),
        );
      } else {
        dismiss(plugin.id);
        if (result.value === undefined) announce(`Removed ${plugin.displayName}`, "polite");
        else if (!plugin.installed) announce(`Installed ${plugin.displayName}`, "polite");
        changes.settle()((previous) => new Map(previous).set(plugin.id, result.value));
      }
      // Only an inventory requested after this reply can decide whether to offer it again.
      setInstallRevision((current) => current + 1);
    }
    return (
      <section className="meridian-plugins__catalog" aria-label={name}>
        <div className="meridian-plugins__line">
          <h2>{name}</h2>
          <button
            type="button"
            className="meridian-clickable-word"
            aria-label={`Refresh ${name} catalog`}
            disabled={refreshing || state.kind === "not-loaded"}
            onClick={() => onRefresh(provider)}
          >
            Refresh catalog
          </button>
        </div>
        {refreshing || state.kind === "not-loaded" ? (
          <LoadingNotice clock={clock} title={`Loading ${name} plugins…`} />
        ) : null}
        {!refreshing && reply?.status === "refused" && (
          <PluginRefusal refusal={reply.refusal} retry={() => onRefresh(provider)} />
        )}
        {state.kind === "failed" && (
          <PluginRefusal refusal={state.refusal} retry={refreshInstalled} />
        )}
        {marketplaceFailure && (
          <PluginRefusal
            refusal={marketplaceFailure}
            onDismiss={() => setMarketplaceFailure(undefined)}
          />
        )}
        {!refreshing && reply?.status === "served" && (
          <MarketplaceList
            provider={provider}
            marketplaces={reply.value.marketplaces}
            onSettled={(failure) => {
              setMarketplaceFailure(failure);
              onRefresh(provider);
            }}
          />
        )}
        {Array.from(attempts, ([id, failure]) =>
          !failure.refusal || matches.some((plugin) => plugin.id === id) ? null : (
            <div className="meridian-plugins__actions" key={id}>
              <strong>{failure.name}</strong>
              <PluginRefusal
                refusal={failure.refusal}
                onDismiss={state.kind === "loaded" ? () => dismiss(id) : undefined}
              />
            </div>
          ),
        )}
        {!refreshing &&
          matches.length === 0 &&
          reply?.status === "served" &&
          state.kind === "loaded" && (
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
                  {plugins.map((plugin) => {
                    const attempt = attempts.get(plugin.id);
                    return (
                      <PluginRow
                        key={structuralKey([plugin.id, String(plugin.accountScoped)])}
                        plugin={plugin}
                        revision={revision}
                        failure={attempt?.refusal}
                        submission={{
                          pending: attempt !== undefined && !attempt.refusal,
                          checking: attempt?.refusal !== undefined && state.kind !== "loaded",
                          submit: (send) => submit(plugin, send),
                        }}
                        onDismiss={() => dismiss(plugin.id)}
                      />
                    );
                  })}
                </ul>
              </div>
            );
          })}
        </StandingContent>
      </section>
    );
  },
);
