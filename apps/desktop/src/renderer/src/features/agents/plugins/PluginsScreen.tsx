import { useCallback, useDeferredValue, useState } from "react";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { ProviderCatalog } from "./ProviderCatalog.js";
import { AddMarketplace } from "./marketplaces/AddMarketplace.js";

import "./PluginsScreen.css";

/** One search across each provider's catalogs, installations and marketplaces. */
export function PluginsScreen(): React.JSX.Element {
  const sections = useProviderSections();
  const scrollbar = useDrawOverlayScrollbar<HTMLDivElement>();
  const [query, setQuery] = useState("");
  const [adding, setAdding] = useState(false);
  const [changes, setChanges] = useState<ReadonlyMap<ProviderId, number>>(() => new Map());
  const [receipt, setReceipt] = useState<string>();
  const search = useDeferredValue(query.trim().toLocaleLowerCase());
  const refresh = useCallback((provider: ProviderId) => {
    setChanges((current) => new Map(current).set(provider, (current.get(provider) ?? 0) + 1));
  }, []);
  return (
    <section className="meridian-plugins" aria-label="Browse plugins">
      <header className="meridian-plugins__header">
        <h1>Browse plugins</h1>
        <a className="meridian-clickable-word" href="#/sidekicks">
          All sidekicks
        </a>
        <label className="meridian-plugins__search">
          <Glyph name="search" />
          <input
            type="search"
            aria-label="Search plugins"
            placeholder="Search plugins"
            value={query}
            onChange={(event) => setQuery(event.currentTarget.value)}
          />
        </label>
        <button
          className="meridian-action-button meridian-action-button--compact meridian-action-button--raised"
          type="button"
          aria-expanded={adding}
          disabled={adding}
          onClick={() => {
            setReceipt(undefined);
            setAdding(true);
          }}
        >
          <Glyph name="plus" /> Add a marketplace
        </button>
      </header>
      {adding && (
        <AddMarketplace
          onCancel={() => setAdding(false)}
          onSettled={(provider, name) => {
            refresh(provider);
            if (name === undefined) return;
            setAdding(false);
            setReceipt(`Added the marketplace ${name}`);
          }}
        />
      )}
      <div className="meridian-plugins__scroll" ref={scrollbar}>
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
          />
        ))}
      </div>
    </section>
  );
}
