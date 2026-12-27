import { useId, type ReactNode } from "react";

import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { WirePercentFigure } from "#renderer/components/WireFigure/WirePercentFigure.js";
import {
  formatClockTime,
  formatDateTime,
  formatZonedDateTime,
} from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { parseInstant } from "#renderer/lib/instant.js";
import { quotaKey } from "#renderer/store/provider-accounts/fold.js";
import { QuotaName } from "./QuotaName.js";
import type { AccountQuotaRow } from "../quota-rows.js";

/**
 * The full-scale value a utilization bar is drawn against, and the clamp on its fill.
 *
 * A reading can exceed its limit and an over-full `<progress>` renders differently across
 * engines, so the bar is clamped and the figure beside it is not: the bar answers "how full",
 * which saturates, and the percentage answers "how much". One, because `Intl` takes a fraction.
 */
const UTILIZATION_BAR_FULL_SCALE = 1;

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
  if (props.rows.length === 0) {
    return (
      <p className="meridian-settings-page__aside">
        {props.limitsReadAt === undefined ? (
          "Not read yet"
        ) : (
          <>
            No usage limits reported · read{" "}
            <WireFigure
              value={formatClockTime(props.limitsReadAt, clockLocale)}
              hoverLabel={formatZonedDateTime(props.limitsReadAt, clockLocale)}
            />
          </>
        )}
      </p>
    );
  }
  return (
    <table className="meridian-accounts__quota" aria-label={`Usage · ${props.label}`}>
      <caption>Usage</caption>
      <thead>
        <tr>
          <th scope="col">Limit</th>
          <th scope="col">Used</th>
          <th scope="col">Resets</th>
          <th scope="col">Last checked</th>
        </tr>
      </thead>
      <tbody>
        {props.rows.map(({ window, behindAccountGeneration }, index) => {
          const nameId = `${tableId}-limit-${String(index)}`;
          const reset = window.resetsAt === undefined ? undefined : parseInstant(window.resetsAt);
          const hasReset =
            reset !== undefined &&
            reset.kind !== "malformed" &&
            reset.epochMilliseconds <= props.now;
          const used = hasReset ? 0 : window.usedPercent;
          return (
            <tr key={quotaKey(window)}>
              <th scope="row" id={nameId}>
                <QuotaName window={window} />
              </th>
              <td>
                <progress
                  aria-labelledby={nameId}
                  className="meridian-accounts__quota-bar"
                  max={UTILIZATION_BAR_FULL_SCALE}
                  value={Math.min(used / 100, UTILIZATION_BAR_FULL_SCALE)}
                />
                {hasReset && "Reset · "}
                <WirePercentFigure percent={used} /> used
              </td>
              <td>
                {window.resetsAt === undefined ? (
                  <span className="meridian-settings-page__aside">Not known</span>
                ) : (
                  <WireFigure
                    value={formatDateTime(window.resetsAt, clockLocale)}
                    hoverLabel={formatZonedDateTime(window.resetsAt, clockLocale)}
                  />
                )}
              </td>
              <td>
                {window.source === "run" && !props.readsByTurn ? "from its last turn · " : "read "}
                <WireFigure
                  value={formatClockTime(window.observedAt, clockLocale)}
                  hoverLabel={formatZonedDateTime(window.observedAt, clockLocale)}
                />
                {behindAccountGeneration && (
                  <div className="meridian-settings-page__aside">
                    From before this account’s credential changed
                  </div>
                )}
              </td>
            </tr>
          );
        })}
      </tbody>
    </table>
  );
}
