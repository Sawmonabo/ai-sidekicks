import { useState } from "react";
import type { PluginMarketplace } from "@ai-sidekicks/contracts/plugin";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";
import { PluginRefusal } from "../components/PluginRefusal.js";

/** Include empty marketplaces. Only those the provider allows can be removed. */
export function MarketplaceList({
  provider,
  marketplaces,
  onRemoved,
}: {
  readonly provider: ProviderId;
  readonly marketplaces: readonly PluginMarketplace[];
  readonly onRemoved: () => void;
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
                onRemoved={onRemoved}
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
  onRemoved,
}: {
  readonly provider: ProviderId;
  readonly name: string;
  readonly onCancel: () => void;
  readonly onRemoved: () => void;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const providerName = useProviderName(provider);
  const [pending, setPending] = useState(false);
  const [failure, setFailure] = useState<ExtendedRefusal>();
  const confirmation = useInlineConfirm(() => {
    if (!pending) onCancel();
  });
  async function remove(): Promise<void> {
    if (pending) return;
    setPending(true);
    setFailure(undefined);
    const reply = await callDaemon(bridge, "plugin.marketplace.remove", { provider, name });
    setPending(false);
    if (reply.status === "refused") setFailure(reply.refusal);
    else onRemoved();
  }
  return (
    <div {...confirmation} className="meridian-plugins__actions">
      <span>
        Remove {name} from {providerName}? This changes the terminal’s marketplaces too.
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
      {failure && <PluginRefusal refusal={failure} />}
    </div>
  );
}
