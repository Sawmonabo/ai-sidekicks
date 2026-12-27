import { useCallback, useDeferredValue, useRef, useState } from "react";
import { PROVIDER_WIRE_TOKEN_MAX_LEN } from "@ai-sidekicks/contracts/provider/driver/methods";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { CatalogHeader } from "#renderer/components/CatalogHeader/CatalogHeader.js";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { RouteLink } from "#renderer/components/RouteLink/RouteLink.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { writeScrollOffset } from "#renderer/lib/scroll/chokepoint.js";
import {
  useDraftProviderRetry,
  useProviderSections,
} from "#renderer/store/providers/hooks/useProviderSections.js";
import { ProviderCatalog } from "./ProviderCatalog.js";
import { AddMarketplace } from "./marketplaces/AddMarketplace.js";

import "./PluginsScreen.css";

/** One search across each provider's catalogs, installations and marketplaces. */
export function PluginsScreen(props: { readonly navigation: WindowStore }): React.JSX.Element {
  const sections = useProviderSections();
  const providerRetry = useDraftProviderRetry();
  const folded = useWindowStore(props.navigation, (state) => state.isFrameFolded);
  const scroll = useRef<HTMLDivElement>(null);
  const scrollbar = useDrawOverlayScrollbar(scroll);
  const addButton = useRef<HTMLButtonElement>(null);
  const [query, setQuery] = useState("");
  const [adding, setAdding] = useState(false);
  const [terminals, setTerminals] = useState<ReadonlyMap<ProviderId, string>>(() => new Map());
  const rememberTerminal = useCallback((provider: ProviderId, terminal: string | undefined) => {
    setTerminals((current) => {
      if (current.get(provider) === terminal) return current;
      const next = new Map(current);
      if (terminal === undefined) next.delete(provider);
      else next.set(provider, terminal);
      return next;
    });
  }, []);
  const [changes, setChanges] = useState<ReadonlyMap<ProviderId, number>>(() => new Map());
  const [receipt, setReceipt] = useState<string>();
  const search = useDeferredValue(query.trim());
  const refresh = useCallback((provider: ProviderId) => {
    setChanges((current) => new Map(current).set(provider, (current.get(provider) ?? 0) + 1));
  }, []);
  function showStart(): void {
    if (scroll.current?.scrollTop) writeScrollOffset(scroll.current, "vertical", 0, "jump-to-head");
  }
  function closeMarketplace(): void {
    setAdding(false);
    addButton.current?.focus();
  }
  return (
    <section className="meridian-plugins" aria-label="Browse plugins">
      <CatalogHeader
        title="Browse plugins"
        foldedBack={
          folded
            ? { label: "Sidekicks", onBack: () => props.navigation.navigate({ kind: "sidekicks" }) }
            : undefined
        }
      />
      <div className="meridian-plugins__toolbar">
        {!folded && (
          <RouteLink
            className="meridian-plugins__back"
            navigation={props.navigation}
            route={{ kind: "sidekicks" }}
          >
            <Glyph name="chevron-left" /> All sidekicks
          </RouteLink>
        )}
        <label className="meridian-plugins__search">
          <Glyph name="search" />
          <input
            type="search"
            aria-label="Search plugins"
            placeholder="Search plugins"
            spellCheck={false}
            maxLength={PROVIDER_WIRE_TOKEN_MAX_LEN}
            autoComplete="off"
            value={query}
            onChange={(event) => {
              showStart();
              setQuery(event.currentTarget.value);
            }}
          />
        </label>
        <button
          ref={addButton}
          className="meridian-action-button meridian-action-button--compact meridian-action-button--raised"
          type="button"
          aria-expanded={adding}
          disabled={providerRetry !== undefined}
          aria-disabled={adding || providerRetry !== undefined}
          onClick={() => {
            if (adding) return;
            showStart();
            setReceipt(undefined);
            setAdding(true);
          }}
        >
          <Glyph name="plus" /> Add a marketplace
        </button>
      </div>
      {providerRetry && <CatalogFailure words="Couldn't load providers" retry={providerRetry} />}
      <div className="meridian-plugins__scroll" ref={scrollbar}>
        <div className="meridian-plugins__content">
          {adding && (
            <AddMarketplace
              terminals={terminals}
              onCancel={closeMarketplace}
              onSettled={(provider, name) => {
                refresh(provider);
                if (name === undefined) return;
                closeMarketplace();
                setReceipt(`Added the marketplace ${name}`);
              }}
            />
          )}
          {receipt && (
            <AnnouncedLine
              className="meridian-plugins__note"
              element="p"
              words={receipt}
              politeness="polite"
            />
          )}
          {sections.map(({ provider, name }) => (
            <ProviderCatalog
              key={provider}
              provider={provider}
              name={name}
              search={search}
              revision={changes.get(provider) ?? 0}
              onRefresh={refresh}
              onTerminal={rememberTerminal}
            />
          ))}
        </div>
      </div>
    </section>
  );
}
