import type {
  ProviderAccountUpdateRequest,
  ProviderWakeHelperState,
} from "@ai-sidekicks/contracts/provider/account/methods";
import type { BillingMode } from "@ai-sidekicks/contracts/provider/account/record";
import { useState, type ReactNode } from "react";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { PreferenceToggleRow } from "#renderer/features/settings/components/PreferenceToggleRow.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import { BILLING_MODE_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";
import { hasPastedCredential } from "../../account-readout.js";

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
      <label className="meridian-accounts__billing">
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
          <PreferenceToggleRow
            control={{ id: `probe-${account.accountId}`, label: "Keep this account fresh" }}
            checked={account.probeEnabled}
            checkedByDefault
            isPending={busy}
            onCheckedChange={(probeEnabled) => void change({ probeEnabled })}
            descriptionLines={[
              !account.probeEnabled
                ? "Automatic checks are off. You can still use Check now."
                : account.observedAuthMode === "oauthToken"
                  ? "Checks limits every five minutes with a short message on the smallest model. Each check counts toward this account’s spend."
                  : `Checks limits every five minutes without spending a turn, signing in or accessing credentials.${hasPastedCredential(account) ? "" : ` ${provider} can renew your login during a check.`}`,
            ]}
          />
          <div className="meridian-accounts__nested">
            <PreferenceToggleRow
              control={{
                id: `start-window-${account.accountId}`,
                label: "Start each usage window as soon as it opens",
              }}
              checked={canStart}
              checkedByDefault={account.probeEnabled}
              isPending={busy || !account.probeEnabled}
              onCheckedChange={(windowStartEnabled) => void change({ windowStartEnabled })}
              descriptionLines={[
                account.probeEnabled
                  ? "Sends one short message on the smallest model at each reset. This costs about one small turn per window."
                  : "Turn on Keep this account fresh to start windows automatically.",
              ]}
            />
            <div
              className="meridian-accounts__nested"
              title={
                canStart ? undefined : "The switch above is off, so nothing wakes this computer."
              }
            >
              <PreferenceToggleRow
                control={{ id: `wake-${account.accountId}`, label: "Wake this computer for it" }}
                checked={canWake}
                checkedByDefault={false}
                isPending={busy || !canStart}
                onCheckedChange={(wakeForWindowStartEnabled) =>
                  void change({ wakeForWindowStartEnabled })
                }
                descriptionLines={[
                  "Wakes this computer for a reset so the new window starts on time.",
                  ...(bridge.app.platform === "win32"
                    ? []
                    : [
                        "Installing the wake helper asks once for an administrator password. Turning this off for every account removes the helper.",
                      ]),
                ]}
              />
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
