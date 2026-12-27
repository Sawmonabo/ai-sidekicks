import { memo, useCallback, useEffect, useRef, useState } from "react";
import type { PluginSummary } from "@ai-sidekicks/contracts/plugin";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useGenerationLatch } from "#renderer/hooks/useGenerationLatch.js";
import { useRowVisibility } from "#renderer/hooks/useRowVisibility.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { type ListedPlugin, type PluginChangeReply } from "./catalog.js";
import { PluginRefusal } from "./components/PluginRefusal.js";
import { PluginRow } from "./PluginRow.js";
import { CatalogPage, PluginPages } from "./CatalogPage.js";
import { useCatalogPage } from "./hooks/useCatalogPage.js";
import { PluginVisibility, PageVisibility } from "./hooks/usePluginDetails.js";
import { usePluginList } from "./hooks/usePluginList.js";
import { MarketplaceList } from "./marketplaces/MarketplaceList.js";
import { type Listing, readListing } from "./services/catalog.js";

interface ProviderCatalogProps {
  readonly provider: ProviderId;
  readonly name: string;
  readonly search: string;
  readonly revision: number;
  readonly onTerminal: (provider: ProviderId, terminal: string | undefined) => void;
  readonly onRefresh: (provider: ProviderId) => void;
}

/** Keep the installed list usable even if the catalog fails. */
export const ProviderCatalog: React.NamedExoticComponent<ProviderCatalogProps> = memo(
  function ProviderCatalog({
    provider,
    name,
    search,
    revision,
    onRefresh,
    onTerminal,
  }: ProviderCatalogProps): React.JSX.Element {
    const bridge = usePlatformBridge();
    const clock = useClock();
    const announce = useAnnounce();
    const observe = useRowVisibility(".meridian-plugins__scroll");
    const observePages = useRowVisibility(".meridian-plugins__scroll", true);
    const [installRevision, setInstallRevision] = useState(0);
    const requestedRefresh = useRef(0);
    const [marketplaceFailure, setMarketplaceFailure] = useState<ExtendedRefusal>();
    const { state, read } = usePluginList(
      structuralKey([provider, String(revision), String(installRevision)]),
      (signal) => {
        const force = requestedRefresh.current !== revision;
        requestedRefresh.current = revision;
        return readListing(bridge, provider, signal, force);
      },
      (listing) => Boolean(listing.catalogFailure || listing.installedFailure),
    );
    const [questions, setQuestions] = useState<readonly { id: string; position: number }[]>([]);
    // An installed-only fallback can have fewer pages or no rows at all. Keep the
    // same terminal's open forms until a complete inventory arrives or they close.
    const [listing, setListing] = useState<Listing>();
    if (state.kind === "loaded" && state.value.first && state.value !== listing) {
      const holding =
        questions.length > 0 &&
        listing?.first?.terminal === state.value.first.terminal &&
        (state.value.catalogFailure || state.value.installedFailure);
      if (!holding) setListing(state.value);
    }
    const terminal = listing?.first?.terminal;
    const currentTerminal =
      state.kind === "loaded" && state.value === listing ? terminal : undefined;
    useEffect(() => {
      onTerminal(provider, currentTerminal);
      return () => onTerminal(provider, undefined);
    }, [onTerminal, provider, currentTerminal]);
    const { reply, retry, page } = useCatalogPage(
      provider,
      search,
      0,
      search ? listing : undefined,
    );
    const first = search ? page : listing?.first;
    const refreshing =
      read !== undefined &&
      (state.kind === "not-loaded" || Boolean(search && listing?.first && !reply));
    const known =
      state.kind === "loaded" && state.value === listing && !state.value.installedFailure;
    // A failed refresh cannot undo a confirmed installation or removal.
    const [confirmed, setConfirmed] = useState<Listing>();
    if (known && state.value !== confirmed) setConfirmed(state.value);
    const changes = useSubjectScopedState<ReadonlyMap<string, PluginSummary | undefined>>(
      confirmed ?? bridge,
      undefined,
      () => new Map(),
    );
    const submissions = useGenerationLatch();
    const registerQuestion = useCallback((id: string, position: number) => {
      const question = { id, position };
      setQuestions((open) => [...open, question]);
      return () => setQuestions((open) => open.filter((item) => item !== question));
    }, []);
    const [attempts, setAttempts] = useState<
      ReadonlyMap<string, { name: string; refusal?: ExtendedRefusal }>
    >(() => new Map());
    const total = first?.total ?? 0;
    const retrying = state.kind !== "not-loaded" && state.retryStanding === "retrying";
    const refreshInstalled =
      retrying || !read ? undefined : (): void => read.refresh("user-request");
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
    function renderRow(entry: ListedPlugin, position: number, stale: boolean): React.JSX.Element {
      const confirmedRow = changes.value.get(entry.id);
      const plugin = !changes.value.has(entry.id)
        ? entry
        : confirmedRow
          ? { ...entry, ...confirmedRow }
          : removed(entry);
      const attempt = attempts.get(plugin.id);
      return (
        <PluginRow
          key={structuralKey([plugin.id, String(plugin.accountScoped)])}
          plugin={plugin}
          revision={revision + installRevision}
          total={total}
          submission={{
            registerQuestion,
            position,
            refusal: attempt?.refusal,
            pending: attempt !== undefined && !attempt.refusal,
            checking: !known || stale || Boolean(search && reply?.status !== "served"),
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
          {refreshing ? (
            <LoadingNotice placement="inline" clock={clock} title={`Loading ${name} plugins…`} />
          ) : null}
          <button
            type="button"
            className="meridian-clickable-word"
            aria-label={`Refresh ${name} catalog`}
            disabled={!read || refreshing || retrying}
            onClick={() => onRefresh(provider)}
          >
            Refresh catalog
          </button>
        </div>
        {listing?.first?.warning && (
          <p className="meridian-plugins__note">{listing.first.warning}</p>
        )}
        {state.kind === "loaded" && state.value.catalogFailure && (
          <PluginRefusal
            refusal={state.value.catalogFailure}
            retry={retrying ? undefined : () => onRefresh(provider)}
          />
        )}
        {state.kind === "loaded" && state.value.installedFailure && (
          <PluginRefusal refusal={state.value.installedFailure} retry={refreshInstalled} />
        )}
        {state.kind === "failed" && (
          <PluginRefusal refusal={state.refusal} retry={refreshInstalled} />
        )}
        {reply?.status === "refused" && <PluginRefusal refusal={reply.refusal} retry={retry} />}
        {state.kind === "loaded" && state.value.installedFailure && first && (
          <p className="meridian-plugins__note">
            Changes are paused until the installed plugins load.
          </p>
        )}
        {marketplaceFailure && (
          <PluginRefusal
            refusal={marketplaceFailure}
            onDismiss={() => setMarketplaceFailure(undefined)}
          />
        )}
        {first &&
          listing &&
          state.kind === "loaded" &&
          state.value === listing &&
          first.marketplaceTotal > 0 &&
          (!search || reply?.status === "served") && (
            <MarketplaceList
              provider={provider}
              key={search}
              first={first}
              listing={listing}
              search={search}
              onSettled={(failure) => {
                setMarketplaceFailure(failure);
                onRefresh(provider);
              }}
            />
          )}
        {Array.from(attempts, ([id, failure]) =>
          !failure.refusal || questions.some((question) => question.id === id) ? null : (
            <div className="meridian-plugins__actions" key={id}>
              <strong>{failure.name}</strong>
              <PluginRefusal
                refusal={failure.refusal}
                onDismiss={known ? () => dismiss(id) : undefined}
              />
            </div>
          ),
        )}
        {!refreshing && first && total === 0 && first.marketplaceTotal === 0 && known && (
          <p className="meridian-plugins__note">
            {listing?.catalogFailure
              ? search
                ? "No installed plugins match."
                : "No plugins installed."
              : search
                ? "Nothing in this catalog matches."
                : "No plugins in this catalog."}
          </p>
        )}
        <PluginVisibility value={observe}>
          <StandingContent isOpening={refreshing}>
            <PageVisibility value={observePages}>
              {listing && first && (
                <PluginPages
                  key={structuralKey([provider, terminal ?? "", search])}
                  count={first.total}
                  questions={questions}
                >
                  {(offset, blockSize) => (
                    <CatalogPage
                      first={first}
                      provider={provider}
                      offset={offset}
                      blockSize={blockSize}
                      search={search}
                      listing={listing}
                      renderRow={renderRow}
                    />
                  )}
                </PluginPages>
              )}
            </PageVisibility>
          </StandingContent>
        </PluginVisibility>
      </section>
    );
  },
);

function removed(entry: ListedPlugin): ListedPlugin {
  const { loadError: _error, ...row } = entry;
  return { ...row, installed: false };
}
