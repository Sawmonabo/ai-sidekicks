import type { ProviderWakeHelperState } from "@ai-sidekicks/contracts/provider/account/methods";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { ReactNode } from "react";
import { WirePercentFigure } from "#renderer/components/WireFigure/WirePercentFigure.js";
import { useDeadlineWake } from "#renderer/hooks/useDeadlineWake.js";
import { MILLISECONDS_PER_MINUTE, parseInstant } from "#renderer/lib/instant.js";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import {
  dayClockChangesAt,
  formatCount,
  formatDuration,
  formatUsdMicros,
} from "#renderer/lib/wire/figures.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useAccountUsage } from "../hooks/useAccountUsage.js";
import type { ReadAccountList } from "../account-readout.js";
import { accountQuotaRowsFrom } from "../quota-rows.js";
import type { ProviderAccountProbeCall } from "../sign-in/flow.js";
import { AccountCheckNow } from "./Account/AccountCheckNow.js";
import { AccountRow } from "./Account/AccountRow.js";
import {
  AccountSpendLine,
  SPEND_MODE_WORDS,
  TokenCount,
  UsageFailure,
} from "./Account/AccountSpendLine.js";
import { AccountUsageControls } from "./Account/AccountUsageControls.js";
import { QuotaTable } from "./QuotaTable.js";

/** One provider read covers every account. The registry still owns the live quota readings. */
export function ProviderUsage(props: {
  readonly section: ProviderSection;
  readonly registry: ReadAccountList;
  readonly selected: ListedProviderAccount | undefined;
  readonly onSelect: (account: ListedProviderAccount) => void;
  readonly renderAccountControls: (account: ListedProviderAccount) => ReactNode;
  readonly onUpdated: (helper: ProviderWakeHelperState | undefined) => void;
  readonly probe: ProviderAccountProbeCall;
  readonly onChecked: () => void;
}): ReactNode {
  const { section, registry } = props;
  const accounts = registry.accounts.filter((account) => account.provider === section.provider);
  if (accounts.length === 0) {
    return (
      <p className="meridian-settings-page__aside">
        No accounts for {section.name}. Sign in to run work on this provider.
      </p>
    );
  }
  return (
    <>
      <h4 className="meridian-settings-page__section-head">{section.name}</h4>
      {!accounts.some((account) => account.isDefault) && (
        <p className="meridian-settings-page__state meridian-settings-page__state--failed">
          No account is marked the default, so new work on {section.name} will not start. Mark one.
        </p>
      )}
      <AccountList {...props} accounts={accounts} />
    </>
  );
}

function AccountList({
  accounts,
  section,
  registry,
  selected,
  renderAccountControls,
  onSelect,
  onUpdated,
  probe,
  onChecked,
}: React.ComponentProps<typeof ProviderUsage> & {
  readonly accounts: readonly ListedProviderAccount[];
}): ReactNode {
  const clock = useClock();
  const rows = accounts.map((account) => {
    const quotas = accountQuotaRowsFrom(registry, account);
    return {
      account,
      quotas,
      canReadLimits: account.observedAuthMode !== "apiKey" || quotas.length > 0,
    };
  });
  const deadlines = rows.flatMap(({ quotas }) =>
    quotas.flatMap(({ window }) => {
      if (window.resetsAt === undefined) return [];
      const reset = parseInstant(window.resetsAt);
      return reset.kind === "malformed" ? [] : [reset.epochMilliseconds];
    }),
  );
  const now = useDeadlineWake(clock, [...deadlines, dayClockChangesAt(clock.now())]);
  const revision = structuralKey([
    ...rows.map(({ account, quotas }) =>
      structuralKey([
        account.accountId,
        account.billingMode,
        account.healthObservedAt ?? "",
        String(account.credentialGeneration),
        ...quotas.map(({ window }) =>
          structuralKey([
            window.limitId,
            window.observedAt,
            String(window.usedPercent),
            window.resetsAt ?? "",
          ]),
        ),
      ]),
    ),
    String(now),
  ]);
  const totals = useAccountUsage({ scope: { provider: section.provider } }, revision);
  const usage = totals.state.kind === "loaded" ? totals.state.value : undefined;
  const tightest = usage?.tightest;
  const payer = accounts.find((account) => account.accountId === tightest?.accountId);
  return (
    <>
      <ul className="meridian-accounts__rows" data-provider={section.provider}>
        {rows.map(({ account, quotas, canReadLimits }) => (
          <li key={account.accountId}>
            <AccountRow
              account={account}
              selected={selected?.accountId === account.accountId}
              nowMilliseconds={clock.now()}
              onSelect={onSelect}
            />
            {canReadLimits && (
              <QuotaTable
                rows={quotas}
                now={now}
                label={account.label}
                readsByTurn={account.observedAuthMode === "oauthToken"}
              />
            )}
            <AccountSpendLine
              summary={usage?.accounts.find((entry) => entry.accountId === account.accountId)}
              revision={revision}
            />
            <AccountUsageControls
              account={account}
              wakeHelper={registry.wakeHelper}
              canReadLimits={canReadLimits}
              onUpdated={onUpdated}
            />
            <AccountCheckNow accountId={account.accountId} probe={probe} onChecked={onChecked} />
            {renderAccountControls(account)}
          </li>
        ))}
      </ul>
      <UsageFailure {...totals} />
      {usage && (
        <>
          <div className="meridian-accounts__figures">
            <span>
              All accounts · today <TokenCount tokens={usage.todayTokens} /> tokens ·{" "}
              {formatUsdMicros(usage.todayCostUsdMicros)}
            </span>
            {tightest && payer && (
              <span>
                Tightest · {payer.label} ·{" "}
                {tightest.label ??
                  (tightest.windowMins === undefined
                    ? "Usage"
                    : formatDuration(tightest.windowMins * MILLISECONDS_PER_MINUTE))}{" "}
                <WirePercentFigure percent={tightest.usedPercent} />
              </span>
            )}
          </div>
          <div className="meridian-accounts__figures">
            Across {formatCount(usage.accounts.length)}{" "}
            {usage.accounts.length === 1 ? "account" : "accounts"} ·{" "}
            {formatUsdMicros(usage.costUsdMicros)} ·{" "}
            {usage.byBillingMode
              .map(
                (share) =>
                  `${formatUsdMicros(share.costUsdMicros)} ${SPEND_MODE_WORDS[share.billingMode]}`,
              )
              .join(", ")}
          </div>
        </>
      )}
    </>
  );
}
