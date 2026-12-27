import { memo, useCallback, useMemo, useRef, useState } from "react";
import { foldName } from "@ai-sidekicks/contracts/name-fold";
import type { PluginCatalogListResponse, PluginSummary } from "@ai-sidekicks/contracts/plugin";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useGenerationLatch } from "#renderer/hooks/useGenerationLatch.js";
import { useRowVisibility } from "#renderer/hooks/useRowVisibility.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { type ListedPlugin, type PluginChangeReply } from "./catalog.js";
import { PluginRefusal } from "./components/PluginRefusal.js";
import { PluginRow } from "./PluginRow.js";
import { CatalogPage, PluginPages } from "./CatalogPage.js";
import { PluginVisibility, PageVisibility } from "./hooks/usePluginDetails.js";
import { usePluginList } from "./hooks/usePluginList.js";
import { MarketplaceList } from "./marketplaces/MarketplaceList.js";
import { readPluginCatalog } from "./services/catalog.js";

interface ProviderCatalogProps {
  readonly provider: ProviderId;
  readonly name: string;
  readonly search: string;
  readonly revision: number;
  readonly onRefresh: (provider: ProviderId) => void;
}

type CatalogReply = DaemonReply<PluginCatalogListResponse>;

/** Keep the installed list usable even if the catalog fails. */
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
    const observe = useRowVisibility(".meridian-plugins__scroll");
    const observePages = useRowVisibility(".meridian-plugins__scroll", true);
    const [installRevision, setInstallRevision] = useState(0);
    const catalogRevision = revision + installRevision;
    const requestedRefresh = useRef(0);
    const { value: catalog } = useSubjectRead<
      CatalogReply,
      { reply: CatalogReply; revision: number } | undefined
    >(
      bridge,
      structuralKey([provider, search]),
      (_key, signal) => {
        // Only the first read after an explicit refresh should contact the marketplace.
        const force = requestedRefresh.current !== revision;
        requestedRefresh.current = revision;
        return readPluginCatalog(bridge, provider, search, 0, signal, force);
      },
      { unsettled: () => undefined, settled: (reply) => ({ reply, revision: catalogRevision }) },
      catalogRevision,
    );
    const reply = catalog?.reply;
    const first = reply?.status === "served" ? reply.value : undefined;
    const refreshing = catalog?.revision !== catalogRevision;
    const [marketplaceFailure, setMarketplaceFailure] = useState<ExtendedRefusal>();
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
    const [questions, setQuestions] = useState<readonly string[]>([]);
    const registerQuestion = useCallback((id: string) => {
      setQuestions((open) => [...open, id]);
      return () => setQuestions((open) => open.filter((key) => key !== id));
    }, []);
    const [attempts, setAttempts] = useState<
      ReadonlyMap<string, { name: string; refusal?: ExtendedRefusal }>
    >(() => new Map());
    const inventory = useMemo(() => {
      if (!installed && !changes.value.size) return undefined;
      const rows = new Map(installed?.map((row) => [row.id, row]));
      for (const [id, row] of changes.value) {
        if (row) rows.set(id, row);
        else rows.delete(id);
      }
      return rows;
    }, [installed, changes.value]);
    const outside = useMemo(() => {
      if (!inventory || !reply || refreshing) return [];
      const needle = foldName(search);
      const catalogIds = new Set(first?.catalogIds);
      return Array.from(inventory.values()).filter(
        (row) =>
          !catalogIds.has(row.id) &&
          (!search ||
            [row.displayName, row.name, row.description, row.marketplace].some((word) =>
              foldName(word).includes(needle),
            )),
      );
    }, [inventory, reply, first, search, refreshing]);
    const total = (first?.total ?? 0) + outside.length;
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
    function renderRow(plugin: ListedPlugin, position: number): React.JSX.Element {
      const attempt = attempts.get(plugin.id);
      return (
        <PluginRow
          key={structuralKey([plugin.id, String(plugin.accountScoped)])}
          plugin={plugin}
          revision={revision}
          position={position}
          total={total}
          submission={{
            registerQuestion,
            refusal: attempt?.refusal,
            pending: attempt !== undefined && !attempt.refusal,
            checking: attempt?.refusal !== undefined && state.kind !== "loaded",
            submit: (send) => submit(plugin, send),
          }}
          onDismiss={() => dismiss(plugin.id)}
        />
      );
    }
    return (
      <section className="meridian-plugins__catalog" aria-label={name}>
        <div className="meridian-plugins__line">
          <h2>{name}</h2>
          {total > 0 && !refreshing && (
            <span className="meridian-plugins__note">{formatCount(total)}</span>
          )}
          {refreshing || state.kind === "not-loaded" ? (
            <LoadingNotice placement="inline" clock={clock} title={`Loading ${name} plugins…`} />
          ) : null}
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
          !failure.refusal || questions.includes(id) ? null : (
            <div className="meridian-plugins__actions" key={id}>
              <strong>{failure.name}</strong>
              <PluginRefusal
                refusal={failure.refusal}
                onDismiss={state.kind === "loaded" ? () => dismiss(id) : undefined}
              />
            </div>
          ),
        )}
        {!refreshing && total === 0 && reply?.status === "served" && state.kind === "loaded" && (
          <p className="meridian-plugins__note">
            {search ? "Nothing in this catalog matches." : "No plugins in this catalog."}
          </p>
        )}
        <PluginVisibility value={observe}>
          <StandingContent isOpening={!reply || state.kind === "not-loaded"}>
            <PageVisibility value={observePages}>
              {catalog && first && (
                <PluginPages count={first.total}>
                  {(offset, blockSize) => (
                    <CatalogPage
                      first={first}
                      provider={provider}
                      offset={offset}
                      blockSize={blockSize}
                      search={search}
                      revision={catalog.revision}
                      installed={inventory}
                      renderRow={renderRow}
                    />
                  )}
                </PluginPages>
              )}
              <PluginPages count={outside.length}>
                {(offset, _blockSize, end) => (
                  <ul className="meridian-plugins__rows">
                    {outside
                      .slice(offset, end)
                      .map((row, index) =>
                        renderRow(
                          { ...row, section: "catalog" },
                          (first?.total ?? 0) + offset + index,
                        ),
                      )}
                  </ul>
                )}
              </PluginPages>
            </PageVisibility>
          </StandingContent>
        </PluginVisibility>
      </section>
    );
  },
);
