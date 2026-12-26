import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { accountControls } from "../../targets.js";
import type { BillingMode } from "@ai-sidekicks/contracts/provider/account/record";
import { useState, type ReactNode } from "react";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import { BILLING_MODE_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

const BILLING_MODES = Object.keys(BILLING_MODE_WORDS) as BillingMode[];

/** Billing remains specific to this account. */
export function AccountUsageControls({
  account,
  onUpdated,
}: {
  readonly account: ListedProviderAccount;
  readonly onUpdated: () => void;
}): ReactNode {
  const bridge = usePlatformBridge();
  const controls = accountControls(account.accountId);
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<ExtendedRefusal>();
  async function change(billingMode: BillingMode): Promise<void> {
    setBusy(true);
    setFailure(undefined);
    const reply = await callDaemon(bridge, "provider.account.update", {
      accountId: account.accountId,
      billingMode,
    });
    setBusy(false);
    if (reply.status === "refused") {
      setFailure(reply.refusal);
      return;
    }
    onUpdated();
  }

  return (
    <div className="meridian-accounts__controls" role="group" aria-label={account.label}>
      <label className="meridian-accounts__billing" {...settingsControlAnchor(controls.billing)}>
        {controls.billing.label}{" "}
        <select
          className="meridian-form__input"
          value={account.billingMode}
          disabled={busy}
          onChange={(event) => void change(event.currentTarget.value as BillingMode)}
        >
          {BILLING_MODES.map((mode) => (
            <option key={mode} value={mode}>
              {BILLING_MODE_WORDS[mode]}
            </option>
          ))}
        </select>
      </label>
      {failure && (
        <InlineRefusal code={failure.code} detail={refusedActWords("update account", failure)} />
      )}
    </div>
  );
}
