import { UsageResets } from "#renderer/components/UsageResets/UsageResets.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { useUsageResets } from "#renderer/services/provider-accounts/hooks/useUsageResets.js";
import { resetControl, showsUsageControls } from "../targets.js";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import { useMemo, type ReactNode } from "react";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { WirePercentFigure } from "#renderer/components/WireFigure/WirePercentFigure.js";
import { useDeadlineWake } from "#renderer/hooks/useDeadlineWake.js";
import { useRelativeTimesNow } from "#renderer/hooks/useRelativeTimesNow.js";
import { MILLISECONDS_PER_MINUTE, parseInstant } from "#renderer/lib/instant.js";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import { PROVIDER_READINESS_STATE_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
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
import { AccountRow, accountRowTimes } from "./Account/AccountRow.js";
import {
  AccountSpendLine,
  SPEND_MODE_WORDS,
  TokenCount,
  UsageFailure,
} from "./Account/AccountSpendLine.js";
import { QuotaTable } from "./QuotaTable.js";

/** One provider read covers every account. The registry still owns the live quota readings. */
export function ProviderUsage(props: {
  readonly section: ProviderSection;
  readonly accounts: readonly ListedProviderAccount[];
  readonly registry: ReadAccountList;
  readonly arrival?: { readonly accountId: string; readonly id: string } | undefined;
  readonly selected: ListedProviderAccount | undefined;
  readonly onSelect: (account: ListedProviderAccount) => void;
  readonly renderAccountControls: (account: ListedProviderAccount) => ReactNode;
}): ReactNode {
  const { section, accounts } = props;
  if (accounts.length === 0) {
    return (
      <p className="meridian-settings-provider__empty">
        {PROVIDER_READINESS_STATE_WORDS.noAccount(section.name)}. Sign in to run work on this
        provider.
      </p>
    );
  }
  return (
    <div className="meridian-accounts">
      {accounts.some((account) => account.isDefault) ? (
        <p className="meridian-settings-page__aside">
          New sessions run on the account marked Default. A sidekick or a workflow step can be set
          to a specific account instead.
          {accounts.length > 1 &&
            " Running sessions switch at the next model request after pending tool calls finish."}
        </p>
      ) : (
        <p className="meridian-settings-page__state meridian-settings-page__state--failed">
          Set a default account to start new sessions with {section.name}.
        </p>
      )}
      <AccountList {...props} />
    </div>
  );
}

function AccountList({
  accounts,
  section,
  registry,
  arrival,
  selected,
  renderAccountControls,
  onSelect,
}: React.ComponentProps<typeof ProviderUsage>): ReactNode {
  const clock = useClock();
  const rows = accounts.map((account) => {
    const quotas = accountQuotaRowsFrom(registry, account);
    return {
      account,
      quotas,
      resets: resetControl(section, account),
      canReadLimits: showsUsageControls(account, quotas.length > 0),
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
  // A changing age or login estimate must never trigger a new usage read.
  const observations = useMemo(() => accountRowTimes(accounts), [accounts]);
  const relativeNow = useRelativeTimesNow(clock, observations.stamps);
  const thresholdNow = useDeadlineWake(clock, observations.deadlines);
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
  const hasMultipleAccounts = usage !== undefined && usage.accounts.length > 1;
  const tightest = usage?.tightest;
  const payer = accounts.find((account) => account.accountId === tightest?.accountId);
  return (
    <>
      <ul className="meridian-accounts__rows" data-provider={section.provider}>
        {rows.map(({ account, quotas, canReadLimits, resets }) => (
          <li key={account.accountId} className="meridian-accounts__item">
            <AccountRow
              account={account}
              controlId={arrival?.accountId === account.accountId ? arrival.id : account.accountId}
              selected={selected?.accountId === account.accountId}
              nowMilliseconds={Math.max(relativeNow, thresholdNow)}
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
            {resets && (
              <AccountResets
                key={account.credentialGeneration}
                account={account}
                control={resets}
              />
            )}
            <AccountSpendLine
              summary={usage?.accounts.find((entry) => entry.accountId === account.accountId)}
              revision={revision}
            />
            {renderAccountControls(account)}
          </li>
        ))}
      </ul>
      <UsageFailure {...totals} />
      {(hasMultipleAccounts || (tightest && payer)) && (
        <>
          <div className="meridian-accounts__figures">
            {hasMultipleAccounts && (
              <span>
                All accounts · today <TokenCount tokens={usage.todayTokens} /> tokens ·{" "}
                {formatUsdMicros(usage.todayCostUsdMicros)}
              </span>
            )}
            {tightest && payer && (
              <span>
                Closest to limit · {hasMultipleAccounts && `${payer.label} · `}
                {tightest.label ??
                  (tightest.windowMins === undefined
                    ? "Usage"
                    : formatDuration(tightest.windowMins * MILLISECONDS_PER_MINUTE))}{" "}
                <WirePercentFigure percent={tightest.usedPercent} />
              </span>
            )}
          </div>
          {hasMultipleAccounts && (
            <div className="meridian-accounts__figures">
              Across {formatCount(usage.accounts.length)} accounts ·{" "}
              {formatUsdMicros(usage.costUsdMicros)} ·{" "}
              {usage.byBillingMode
                .map(
                  (share) =>
                    `${formatUsdMicros(share.costUsdMicros)} ${SPEND_MODE_WORDS[share.billingMode]}`,
                )
                .join(", ")}
            </div>
          )}
        </>
      )}
    </>
  );
}

function AccountResets({
  account,
  control,
}: {
  readonly account: ListedProviderAccount;
  readonly control: NonNullable<ReturnType<typeof resetControl>>;
}): ReactNode {
  const resets = useUsageResets(account);
  const count = account.resetCreditsAvailable;
  return (
    <div className="meridian-accounts__controls" {...settingsControlAnchor(control)}>
      <UsageResets
        {...resets}
        label={control.label}
        disabled={count === 0}
        className="meridian-settings-page__action meridian-action-button"
      />
      <span>
        {count === null ? (
          "Check availability"
        ) : count === 0 ? (
          "None available"
        ) : (
          <>
            <WireFigure value={formatCount(count)} /> available
          </>
        )}
      </span>
    </div>
  );
}
