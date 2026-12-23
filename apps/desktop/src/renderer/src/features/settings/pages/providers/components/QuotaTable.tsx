import { useMemo, type ReactNode } from "react";

import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { WirePercentFigure } from "#renderer/components/WireFigure/WirePercentFigure.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import {
  formatClockTime,
  formatDateTime,
  formatDuration,
  formatWholeDuration,
  formatZonedDateTime,
} from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { MILLISECONDS_PER_MINUTE, parseInstant } from "#renderer/lib/instant.js";
import { quotaKey } from "#renderer/store/provider-accounts/fold.js";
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
}): ReactNode {
  const clockLocale = useClockLocale();
  if (props.rows.length === 0) {
    return <Nothing kind="empty" placement="inline" title="Not read yet" />;
  }
  return (
    <table className="meridian-accounts__quota" aria-label={`Usage · ${props.label}`}>
      <caption>Usage</caption>
      <thead>
        <tr>
          <th scope="col">Limit</th>
          <th scope="col">Used</th>
          <th scope="col">Resets</th>
          <th scope="col">Observed</th>
        </tr>
      </thead>
      <tbody>
        {props.rows.map(({ window }) => {
          const reset = window.resetsAt === undefined ? undefined : parseInstant(window.resetsAt);
          const hasReset =
            reset !== undefined &&
            reset.kind !== "malformed" &&
            reset.epochMilliseconds <= props.now;
          const used = hasReset ? 0 : window.usedPercent;
          return (
            <tr key={quotaKey(window)}>
              <th scope="row">
                {window.label && <span>{window.label}</span>}
                {window.label && window.windowMins !== undefined ? " · " : null}
                <WindowLength window={window} />
              </th>
              <td>
                <progress
                  aria-label={window.label ?? "Usage"}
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
              </td>
            </tr>
          );
        })}
      </tbody>
      {props.rows.some((row) => row.behindAccountGeneration) && (
        <tfoot>
          <tr>
            <td colSpan={4}>From before this account’s credential changed</td>
          </tr>
        </tfoot>
      )}
    </table>
  );
}

/**
 * How long a window runs, read as a duration, with the minutes the provider reported in its hover
 * label; nothing for a window the provider sent with no length.
 */
function WindowLength(props: { readonly window: AccountQuotaRow["window"] }): ReactNode {
  const { windowMins } = props.window;
  return windowMins === undefined ? null : <WindowMinutes windowMins={windowMins} />;
}

// A window's length in minutes, read as a duration with the minutes in its hover label.
function WindowMinutes(props: { readonly windowMins: number }): React.JSX.Element {
  const { windowMins } = props;
  const duration = useMemo(
    () => formatDuration(windowMins * MILLISECONDS_PER_MINUTE),
    [windowMins],
  );
  const minutes = useMemo(() => formatWholeDuration(windowMins, "minute"), [windowMins]);
  return <WireFigure value={duration} hoverLabel={minutes} />;
}
