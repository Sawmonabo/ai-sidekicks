import type {
  ProviderAccountUpdateRequest,
  ProviderWakeHelperState,
} from "@ai-sidekicks/contracts/provider/account/methods";
import type { BillingMode } from "@ai-sidekicks/contracts/provider/account/record";
import { useState, type ReactNode } from "react";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { Switch } from "#renderer/components/Switch/Switch.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import { BILLING_MODE_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";

const BILLING_MODES = Object.keys(BILLING_MODE_WORDS) as BillingMode[];

/** The switches act on this account alone. Turning off a parent preserves the child's setting. */
export function AccountUsageControls({
  account,
  canReadLimits,
  wakeHelper,
  onUpdated,
}: {
  readonly account: ListedProviderAccount;
  readonly canReadLimits: boolean;
  readonly wakeHelper: ProviderWakeHelperState | undefined;
  readonly onUpdated: (wakeHelper: ProviderWakeHelperState | undefined) => void;
}): ReactNode {
  const bridge = usePlatformBridge();
  const provider = useProviderName(account.provider);
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<ExtendedRefusal>();
  const [installFailure, setInstallFailure] = useState<string>();
  const canStart = account.probeEnabled && account.windowStartEnabled;
  const canWake = canStart && account.wakeForWindowStartEnabled;
  async function change(settings: Omit<ProviderAccountUpdateRequest, "accountId">): Promise<void> {
    setBusy(true);
    setFailure(undefined);
    if (settings.wakeForWindowStartEnabled !== undefined) setInstallFailure(undefined);
    const reply = await callDaemon(bridge, "provider.account.update", {
      accountId: account.accountId,
      ...settings,
    });
    setBusy(false);
    if (reply.status === "refused") {
      setFailure(reply.refusal);
      return;
    }
    const helper = reply.value.wakeHelper;
    if (settings.wakeForWindowStartEnabled && helper?.state === "notInstalled") {
      setInstallFailure(helper.reason);
    }
    onUpdated(helper);
  }

  return (
    <div className="meridian-accounts__controls" role="group" aria-label={account.label}>
      <label>
        Billing{" "}
        <select
          className="meridian-form__input"
          value={account.billingMode}
          disabled={busy}
          onChange={(event) =>
            void change({ billingMode: event.currentTarget.value as BillingMode })
          }
        >
          {BILLING_MODES.map((mode) => (
            <option key={mode} value={mode}>
              {BILLING_MODE_WORDS[mode]}
            </option>
          ))}
        </select>
      </label>
      {canReadLimits && (
        <>
          <Switch
            label="Keep this account fresh"
            checked={account.probeEnabled}
            disabled={busy}
            onCheckedChange={(probeEnabled) => void change({ probeEnabled })}
          />
          <div className="meridian-settings-page__aside">
            {!account.probeEnabled
              ? "Off · updates only when asked"
              : account.observedAuthMode === "oauthToken"
                ? "Its limits are checked every five minutes with one short message on the smallest model, whether or not this page is open. Each check counts toward this account’s spend."
                : `Read every five minutes, whether or not this page is open. The read asks ${provider} for this account’s own limits, spends nothing, signs nothing in and touches no credential.`}
            {account.probeEnabled &&
              account.observedAuthMode !== "oauthToken" &&
              account.observedAuthMode !== "apiKey" &&
              ` Answering that read lets ${provider} renew its own login.`}
          </div>
          <div className="meridian-accounts__controls">
            <Switch
              label="Start each usage window as soon as it opens"
              checked={canStart}
              disabled={busy || !account.probeEnabled}
              onCheckedChange={(windowStartEnabled) => void change({ windowStartEnabled })}
            />
            <div className="meridian-settings-page__aside">
              {account.probeEnabled
                ? "When a window resets, one short message on the smallest model starts the new window right away, so its clock runs from now. About one small turn per window, on this account."
                : "Keep this account fresh is off, so nothing starts a window."}
            </div>
            <div
              className="meridian-accounts__controls"
              title={
                canStart ? undefined : "The switch above is off, so nothing wakes this computer."
              }
            >
              <Switch
                label="Wake this computer for it"
                checked={canWake}
                disabled={busy || !canStart}
                onCheckedChange={(wakeForWindowStartEnabled) =>
                  void change({ wakeForWindowStartEnabled })
                }
              />
              <div className="meridian-settings-page__aside">
                A window that resets while this computer sleeps starts at the reset, not at the next
                wake.
              </div>
              {bridge.app.platform !== "win32" && (
                <div className="meridian-settings-page__aside">
                  Turning this on installs a small helper that asks once for an administrator
                  password and does nothing but schedule wakes. Turning it off on every account
                  removes it.
                </div>
              )}
              {canWake && wakeHelper?.state === "turnedOff" && (
                <div>
                  The wake helper is turned off in System Settings › General › Login Items &amp;
                  Extensions, so this Mac starts the window at the next wake.
                </div>
              )}
              {canWake && wakeHelper?.state === "missing" && (
                <div>The wake helper is missing. Turn this off and on to install it again.</div>
              )}
              {installFailure && (
                <div role="alert">The helper was not installed: {installFailure}</div>
              )}
            </div>
          </div>
        </>
      )}
      {failure && (
        <InlineRefusal code={failure.code} detail={refusedActWords("update account", failure)} />
      )}
    </div>
  );
}
