import type {
  ProviderAccountUsageGrouping,
  ProviderAccountUsageSummary,
} from "@ai-sidekicks/contracts/provider/account/methods";
import type { BillingMode } from "@ai-sidekicks/contracts/provider/account/record";
import { useState, type ReactNode } from "react";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatCompactCount, formatCount, formatUsdMicros } from "#renderer/lib/wire/figures.js";
import { useAccountUsage } from "../../hooks/useAccountUsage.js";

/** How a cost was paid, beside the account figure and each share of the total. */
export const SPEND_MODE_WORDS: Readonly<Record<BillingMode, string>> = {
  subscription: "on the plan",
  metered: "metered",
  unknown: "billing not set",
};

/** A compact token count with the full count on hover. */
export function TokenCount({ tokens }: { readonly tokens: number }): ReactNode {
  return <WireFigure value={formatCompactCount(tokens)} hoverLabel={formatCount(tokens)} />;
}

/** A failed read gives the same retry on provider totals and the open account breakdown. */
export function UsageFailure({ state, read }: ReturnType<typeof useAccountUsage>): ReactNode {
  if (state.kind !== "failed") return null;
  return (
    <InlineRefusal
      code={state.refusal.code}
      detail="Couldn't load usage"
      attempt={state.refusal}
      onTryAgain={state.retryStanding === "spent" ? () => read.refresh("user-request") : undefined}
      isQuiet
    />
  );
}

/** Only an open breakdown asks the service for individual days or models. */
export function AccountSpendLine({
  summary,
  revision,
}: {
  readonly summary: ProviderAccountUsageSummary | undefined;
  readonly revision: string;
}): ReactNode {
  const [groupBy, setGroupBy] = useState<ProviderAccountUsageGrouping>();
  return (
    <>
      {summary && (
        <div className="meridian-accounts__figures">
          <span>
            Lifetime spend · {formatUsdMicros(summary.costUsdMicros)} ·{" "}
            {SPEND_MODE_WORDS[summary.billingMode]}
          </span>
          <button
            className="meridian-clickable-word"
            type="button"
            aria-expanded={groupBy !== undefined}
            onClick={() => setGroupBy(groupBy === undefined ? "day" : undefined)}
          >
            Today <TokenCount tokens={summary.todayTokens} /> tokens ·{" "}
            {formatUsdMicros(summary.todayCostUsdMicros)} · This week{" "}
            <TokenCount tokens={summary.thisWeekTokens} /> tokens
          </button>
        </div>
      )}
      {summary && groupBy && (
        <UsageBreakdown
          summary={summary}
          revision={revision}
          groupBy={groupBy}
          onChoose={setGroupBy}
        />
      )}
    </>
  );
}

function UsageBreakdown({
  summary,
  revision,
  groupBy,
  onChoose,
}: {
  readonly summary: ProviderAccountUsageSummary;
  readonly revision: string;
  readonly groupBy: ProviderAccountUsageGrouping;
  readonly onChoose: (groupBy: ProviderAccountUsageGrouping) => void;
}): ReactNode {
  const breakdown = useAccountUsage({ scope: { accountId: summary.accountId }, groupBy }, revision);
  const usage = breakdown.state.kind === "loaded" ? breakdown.state.value : undefined;
  return (
    <>
      <div className="meridian-settings-page__actions">
        <button
          type="button"
          className="meridian-clickable-word"
          aria-pressed={groupBy === "day"}
          onClick={() => onChoose("day")}
        >
          By day
        </button>
        <button
          type="button"
          className="meridian-clickable-word"
          aria-pressed={groupBy === "model"}
          onClick={() => onChoose("model")}
        >
          By model
        </button>
      </div>
      <UsageFailure {...breakdown} />
      {usage && (
        <table className="meridian-accounts__quota">
          <thead>
            <tr>
              <th scope="col">{groupBy === "day" ? "Day" : "Model"}</th>
              <th scope="col">Tokens</th>
              <th scope="col">Spend · {SPEND_MODE_WORDS[summary.billingMode]}</th>
            </tr>
          </thead>
          <tbody>
            {usage.rows.map((row) => (
              <tr key={structuralKey([groupBy, row.day ?? row.model ?? ""])}>
                <th scope="row">{row.day ?? row.model ?? "Not reported"}</th>
                <td>{formatCount(row.tokens)}</td>
                <td>{row.costUsdMicros === null ? null : formatUsdMicros(row.costUsdMicros)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </>
  );
}
