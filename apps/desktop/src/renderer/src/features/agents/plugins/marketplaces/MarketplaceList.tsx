import { useRef, useState } from "react";
import type { PluginCatalogListResponse } from "@ai-sidekicks/contracts/plugin";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";

import { PluginRefusal } from "../components/PluginRefusal.js";
import { useCatalogPage } from "../hooks/useCatalogPage.js";
import { type Listing, PLUGINS_PER_PAGE } from "../services/catalog.js";

/** Include empty marketplaces. Only those the provider allows can be removed. */
export function MarketplaceList({
  provider,
  first,
  listing,
  search,
  onSettled,
}: {
  readonly provider: ProviderId;
  readonly first: PluginCatalogListResponse;
  readonly listing: Listing;
  readonly search: string;
  readonly onSettled: (failure: ExtendedRefusal | undefined) => void;
}): React.JSX.Element | null {
  const [removing, setRemoving] = useState<string>();
  const trigger = useRef<HTMLButtonElement>(null);
  const clock = useClock();
  const [start, setStart] = useState(0);
  const offset = start < first.marketplaceTotal ? start : 0;
  const { reply, retry } = useCatalogPage(provider, search, offset, offset ? listing : undefined);
  const marketplaces =
    offset === 0
      ? first.marketplaces
      : reply?.status === "served"
        ? reply.value.marketplaces
        : undefined;
  return (
    <div className="meridian-plugins__markets">
      <span>Marketplaces</span>
      {first.marketplaceTotal > PLUGINS_PER_PAGE && (
        <>
          <button
            type="button"
            className="meridian-clickable-word"
            aria-label="Previous marketplaces"
            disabled={removing !== undefined || !offset}
            onClick={() => setStart(offset - PLUGINS_PER_PAGE)}
          >
            Previous
          </button>
          <button
            type="button"
            className="meridian-clickable-word"
            aria-label="Next marketplaces"
            disabled={removing !== undefined || offset + PLUGINS_PER_PAGE >= first.marketplaceTotal}
            onClick={() => setStart(offset + PLUGINS_PER_PAGE)}
          >
            Next
          </button>
        </>
      )}
      {reply?.status === "refused" ? (
        <PluginRefusal refusal={reply.refusal} retry={retry} />
      ) : (
        !marketplaces && (
          <LoadingNotice placement="inline" clock={clock} title="Loading marketplaces…" />
        )
      )}
      {marketplaces?.map(({ name, removable }) => (
        <div key={name} className="meridian-plugins__market">
          <code>{name}</code>
          {removable && (
            <button
              className="meridian-clickable-word"
              type="button"
              aria-label={`Remove marketplace ${name}`}
              aria-expanded={removing === name}
              aria-disabled={removing !== undefined}
              onClick={(event) => {
                if (removing !== undefined) return;
                trigger.current = event.currentTarget;
                setRemoving(name);
              }}
            >
              Remove
            </button>
          )}
        </div>
      ))}
      {removing !== undefined && (
        <RemoveMarketplace
          provider={provider}
          name={removing}
          onCancel={() => {
            setRemoving(undefined);
            trigger.current?.focus();
          }}
          onSettled={(failure) => {
            setRemoving(undefined);
            onSettled(failure);
          }}
        />
      )}
    </div>
  );
}

function RemoveMarketplace({
  provider,
  name,
  onCancel,
  onSettled,
}: {
  readonly provider: ProviderId;
  readonly name: string;
  readonly onCancel: () => void;
  readonly onSettled: (failure: ExtendedRefusal | undefined) => void;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const providerName = useProviderName(provider);
  const [pending, setPending] = useState(false);
  const confirmation = useInlineConfirm(() => {
    if (!pending) onCancel();
  });
  async function remove(): Promise<void> {
    if (pending) return;
    setPending(true);
    const reply = await callDaemon(bridge, "plugin.marketplace.remove", { provider, name });
    setPending(false);
    onSettled(reply.status === "refused" ? reply.refusal : undefined);
  }
  return (
    <div {...confirmation} className="meridian-plugins__marketplace">
      <span>
        Remove <code>{name}</code> from {providerName} in the terminal and on all its accounts in
        Sidekicks?
      </span>
      <div className="meridian-plugins__actions">
        <button
          type="button"
          className="meridian-action-button meridian-action-button--compact meridian-action-button--outline"
          disabled={pending}
          onClick={onCancel}
        >
          Cancel
        </button>
        <button
          className="meridian-action-button meridian-action-button--compact meridian-action-button--destructive meridian-action-button--raised"
          type="button"
          disabled={pending}
          onClick={() => void remove()}
        >
          {pending ? "Removing…" : "Remove"}
        </button>
      </div>
    </div>
  );
}
