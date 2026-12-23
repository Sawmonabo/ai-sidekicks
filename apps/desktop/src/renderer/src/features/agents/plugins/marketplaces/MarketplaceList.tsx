import { useRef, useState } from "react";
import type { PluginMarketplace } from "@ai-sidekicks/contracts/plugin";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";

/** Include empty marketplaces. Only those the provider allows can be removed. */
export function MarketplaceList({
  provider,
  marketplaces,
  onSettled,
}: {
  readonly provider: ProviderId;
  readonly marketplaces: readonly PluginMarketplace[];
  readonly onSettled: (failure: ExtendedRefusal | undefined) => void;
}): React.JSX.Element | null {
  const [removing, setRemoving] = useState<string>();
  const trigger = useRef<HTMLButtonElement>(null);
  if (!marketplaces.length) return null;
  return (
    <div className="meridian-plugins__markets">
      <span>Marketplaces</span>
      {marketplaces.map(({ name, removable }) => (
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
