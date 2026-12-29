import "./ProviderUsage.css";

import { UsageResets } from "#renderer/components/UsageResets/UsageResets.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { useUsageResets } from "#renderer/services/provider-accounts/hooks/useUsageResets.js";
import { resetControl, showsUsageControls } from "../targets.js";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import { useContext, useMemo, type ReactNode } from "react";
import { ReadVisibilityContext } from "#renderer/components/LoadingNotice/context.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { WirePercentFigure } from "#renderer/components/WireFigure/WirePercentFigure.js";
import { useDeadlineWake } from "#renderer/hooks/useDeadlineWake.js";
import { useRelativeTimesNow } from "#renderer/hooks/useRelativeTimesNow.js";
import { parseInstant } from "#renderer/lib/instant.js";
import {
  type ListedProviderAccount,
  SPEND_MODE_WORDS,
} from "#renderer/lib/provider-accounts/listing.js";
import { PROVIDER_READINESS_STATE_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { dayClockChangesAt, formatCount, formatUsdMicros } from "#renderer/lib/wire/figures.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useAccountUsage } from "../hooks/useAccountUsage.js";
import type { ReadAccountList } from "../account-readout.js";
import { accountQuotaRowsFrom } from "../quota-rows.js";
import { AccountRow, accountRowTimes } from "./Account/AccountRow.js";
import { AccountSpendLine, TokenCount, UsageFailure } from "./Account/AccountSpendLine.js";
import { QuotaName } from "./QuotaName.js";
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
      {accounts.length > 1 && accounts.some((account) => account.isDefault) && (
        <p className="meridian-settings-page__aside">
          New and running sessions follow the default unless pinned to an account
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
    const subject = structuralKey([account.accountId, String(account.credentialGeneration)]);
    return {
      account,
      quotas,
      subject,
      revision: structuralKey([
        subject,
        account.billingMode,
        account.healthObservedAt ?? "",
        ...quotas.map(({ window }) =>
          structuralKey([
            window.limitId,
            window.observedAt,
            String(window.usedPercent),
            window.resetsAt ?? "",
          ]),
        ),
      ]),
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
  // Moving the default account can reorder the list without changing who paid.
  const totals = useAccountUsage(
    { scope: { provider: section.provider } },
    structuralKey([String(now), ...rows.map((row) => row.revision).sort()]),
    rows.map((row) => row.subject).sort(),
  );
  const usage = totals.state.kind === "loaded" ? totals.state.value : undefined;
  const isReading = totals.state.kind === "not-loaded";
  const accountCount = usage?.accounts.length ?? accounts.length;
  const hasMultipleAccounts = accountCount > 1;
  // Reserve one line while reading. Only the service can name the closest current limit.
  const awaitingLimit =
    isReading && rows.some(({ quotas }) => quotas.some((row) => !row.behindAccountGeneration));
  const tightest = usage?.tightest;
  const payer = accounts.find((account) => account.accountId === tightest?.accountId);
  const showLimit = awaitingLimit || payer !== undefined;
  return (
    <>
      <ul className="meridian-accounts__rows" data-provider={section.provider}>
        {rows.map(({ account, quotas, canReadLimits, resets, subject, revision }) => (
          <li
            key={account.accountId}
            className="meridian-accounts__item"
            aria-label={account.label}
          >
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
                limitsReadAt={account.limitsReadAt}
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
              key={subject}
              isReading={isReading}
              summary={usage?.accounts.find((entry) => entry.accountId === account.accountId)}
              revision={structuralKey([String(now), revision])}
            />
            {renderAccountControls(account)}
          </li>
        ))}
      </ul>
      <UsageFailure {...totals} />
      {totals.state.kind !== "failed" && (hasMultipleAccounts || showLimit) && (
        <div className="meridian-accounts__figures" aria-busy={isReading}>
          {hasMultipleAccounts && (
            <>
              <span>
                All accounts · today
                {usage && (
                  <>
                    {" "}
                    <TokenCount tokens={usage.todayTokens} /> tokens ·{" "}
                    {formatUsdMicros(usage.todayCostUsdMicros)}
                  </>
                )}
              </span>
              <span>
                Across {formatCount(accountCount)} accounts
                {usage && (
                  <>
                    {" · "}
                    {formatUsdMicros(usage.costUsdMicros)} ·{" "}
                    {usage.byBillingMode
                      .map(
                        (share) =>
                          `${formatUsdMicros(share.costUsdMicros)} ${SPEND_MODE_WORDS[share.billingMode]}`,
                      )
                      .join(", ")}
                  </>
                )}
              </span>
            </>
          )}
          {showLimit && (
            <span>
              {tightest && payer && (
                <>
                  Closest to limit · {hasMultipleAccounts && `${payer.label} · `}
                  <QuotaName window={tightest} />{" "}
                  <WirePercentFigure percent={tightest.usedPercent} />
                </>
              )}
            </span>
          )}
        </div>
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
  const visible = useContext(ReadVisibilityContext);
  const resets = useUsageResets(account, visible);
  const count = account.resetCreditsAvailable;
  return (
    <div className="meridian-settings-account-resets" {...settingsControlAnchor(control)}>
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
