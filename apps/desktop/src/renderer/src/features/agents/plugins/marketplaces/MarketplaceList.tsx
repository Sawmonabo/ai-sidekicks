import { useState } from "react";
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
  if (!marketplaces.length) return null;
  return (
    <div className="meridian-plugins__markets">
      <span className="meridian-plugins__note">Marketplaces</span>
      {marketplaces.map(({ name, removable }) => (
        <div key={name} className="meridian-plugins__actions">
          <span>{name}</span>
          {removable &&
            (removing === name ? (
              <RemoveMarketplace
                provider={provider}
                name={name}
                onCancel={() => setRemoving(undefined)}
                onSettled={onSettled}
              />
            ) : (
              <button
                className="meridian-clickable-word"
                type="button"
                aria-label={`Remove marketplace ${name}`}
                disabled={removing !== undefined}
                onClick={() => setRemoving(name)}
              >
                Remove
              </button>
            ))}
        </div>
      ))}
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
    <div {...confirmation} className="meridian-plugins__actions">
      <span>
        Remove {name} from {providerName} in the terminal and on all its accounts in Sidekicks?
      </span>
      <button
        type="button"
        className="meridian-clickable-word"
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
  );
}
