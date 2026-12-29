import "./AccountSpendLine.css";

import type {
  ProviderAccountUsageGrouping,
  ProviderAccountUsageSummary,
} from "@ai-sidekicks/contracts/provider/account/methods";
import { SPEND_MODE_WORDS } from "#renderer/lib/provider-accounts/listing.js";
import { useState, type ReactNode } from "react";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatCompactCount, formatCount, formatUsdMicros } from "#renderer/lib/wire/figures.js";
import { useAccountUsage } from "../../hooks/useAccountUsage.js";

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
  isReading,
  revision,
}: {
  readonly isReading: boolean;
  readonly summary: ProviderAccountUsageSummary | undefined;
  readonly revision: string;
}): ReactNode {
  const [groupBy, setGroupBy] = useState<ProviderAccountUsageGrouping>();
  const expanded = summary !== undefined && groupBy !== undefined;
  return (
    <>
      {(summary || isReading) && (
        <button
          className="meridian-disclosure-trigger meridian-settings-spend"
          type="button"
          aria-busy={isReading}
          disabled={isReading}
          aria-expanded={expanded}
          onClick={() => setGroupBy(groupBy === undefined ? "day" : undefined)}
        >
          <span className="meridian-settings-spend__figures">
            <span>
              Lifetime spend
              {summary && (
                <span>
                  <strong>{formatUsdMicros(summary.costUsdMicros)}</strong> ·{" "}
                  {SPEND_MODE_WORDS[summary.billingMode]}
                </span>
              )}
            </span>
            <span>
              Today
              {summary && (
                <span>
                  <strong>
                    <TokenCount tokens={summary.todayTokens} /> tokens
                  </strong>{" "}
                  · {formatUsdMicros(summary.todayCostUsdMicros)}
                </span>
              )}
            </span>
            <span>
              This week
              {summary && (
                <strong>
                  <TokenCount tokens={summary.thisWeekTokens} /> tokens
                </strong>
              )}
            </span>
          </span>
          <Glyph name={expanded ? "chevron-down" : "chevron-right"} />
        </button>
      )}
      {expanded && (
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
      <div className="meridian-settings-page__actions meridian-settings-spend__grouping">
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
        <table className="meridian-settings-spend__breakdown">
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
