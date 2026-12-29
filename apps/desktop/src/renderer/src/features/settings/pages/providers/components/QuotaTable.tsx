import "./QuotaTable.css";

import { useId, type ReactNode } from "react";

import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { WirePercentFigure } from "#renderer/components/WireFigure/WirePercentFigure.js";
import { parseInstant } from "#renderer/lib/instant.js";
import {
  formatDayClock,
  formatExactPercent,
  formatZonedDateTime,
} from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { quotaKey } from "#renderer/store/provider-accounts/fold.js";
import type { AccountQuotaRow } from "../quota-rows.js";
import { QuotaName } from "./QuotaName.js";

/** A provider may publish many limits of the same length, or several lengths for one limit. */
export function QuotaTable(props: {
  readonly rows: readonly AccountQuotaRow[];
  readonly now: number;
  readonly label: string;
  readonly readsByTurn: boolean;
  readonly limitsReadAt: string | undefined;
}): ReactNode {
  const clockLocale = useClockLocale();
  const tableId = useId();
  const { rows, now } = props;

  function time(stamp: string): ReactNode {
    return (
      <WireFigure
        value={formatDayClock(stamp, now, clockLocale)}
        hoverLabel={formatZonedDateTime(stamp, clockLocale)}
      />
    );
  }

  function reading({ window }: AccountQuotaRow): ReactNode {
    return (
      <span>
        {window.source === "run" && !props.readsByTurn ? "From its last turn · " : "Read "}
        {time(window.observedAt)}
      </span>
    );
  }

  const first = rows[0];
  if (!first) {
    return (
      <p className="meridian-settings-page__aside">
        {props.limitsReadAt === undefined ? (
          "Usage not read yet"
        ) : (
          <>No usage limits reported · Read {time(props.limitsReadAt)}</>
        )}
      </p>
    );
  }

  // Readings from a previous login or a different source must stay with their own limits.
  const sameReading = rows.every(
    ({ window }) =>
      window.observedAt === first.window.observedAt && window.source === first.window.source,
  );
  const allStale = rows.every((row) => row.behindAccountGeneration);
  const staleNotice = (
    <span className="meridian-settings-provider__attention">
      From before this account’s credential changed
    </span>
  );

  return (
    <table className="meridian-settings-quota" aria-label={`Usage · ${props.label}`}>
      <caption>
        <span className="meridian-settings-quota__heading">
          <strong>Usage</strong>
          {sameReading && reading(first)}
        </span>
      </caption>
      <tbody>
        {rows.map((row, index) => {
          const { window, behindAccountGeneration } = row;
          const nameId = `${tableId}-limit-${String(index)}`;
          const reset = window.resetsAt === undefined ? undefined : parseInstant(window.resetsAt);
          const hasReset =
            reset !== undefined && reset.kind === "instant" && reset.epochMilliseconds <= now;
          const used = hasReset ? 0 : window.usedPercent;
          return (
            <tr key={quotaKey(window)}>
              <th scope="row" id={nameId}>
                <QuotaName window={window} />
              </th>
              <td className="meridian-settings-quota__meter">
                <progress
                  aria-labelledby={nameId}
                  aria-valuetext={used > 100 ? formatExactPercent(used) : undefined}
                  max={100}
                  value={Math.min(used, 100)}
                />
              </td>
              <td className="meridian-settings-quota__used">
                {hasReset && "Reset · "}
                <WirePercentFigure percent={used} /> used
              </td>
              <td className="meridian-settings-quota__reset">
                {window.resetsAt === undefined ? (
                  "Reset unknown"
                ) : (
                  <>
                    {!hasReset && "Resets "}
                    {time(window.resetsAt)}
                  </>
                )}
              </td>
              {(!sameReading || (behindAccountGeneration && !allStale)) && (
                <td className="meridian-settings-quota__note">
                  {!sameReading && reading(row)}
                  {!allStale && behindAccountGeneration && staleNotice}
                </td>
              )}
            </tr>
          );
        })}
      </tbody>
      {allStale && (
        <tfoot>
          <tr>
            <td colSpan={4}>{staleNotice}</td>
          </tr>
        </tfoot>
      )}
    </table>
  );
}
