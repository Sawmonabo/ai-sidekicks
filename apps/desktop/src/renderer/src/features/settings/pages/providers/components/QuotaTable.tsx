import { useMemo, type ReactNode } from "react";

import { Chip } from "#renderer/components/Chip/Chip.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { WirePercentFigure } from "#renderer/components/WireFigure/WirePercentFigure.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { codeWords } from "#renderer/lib/code-words.js";
import {
  formatDateTime,
  formatDuration,
  formatWholeDuration,
  formatZonedDateTime,
} from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { MILLISECONDS_PER_MINUTE } from "#renderer/lib/instant.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import type { AccountQuotaRow } from "../quota-rows.js";

/**
 * The full-scale value a utilization bar is drawn against, and the clamp on its fill.
 *
 * A reading can exceed its limit and an over-full `<progress>` renders differently across
 * engines, so the bar is clamped and the figure beside it is not: the bar answers "how full",
 * which saturates, and the percentage answers "how much". One, because `Intl` takes a fraction.
 */
const UTILIZATION_BAR_FULL_SCALE = 1;

/**
 * One account's per-window quota table, one row per window of each limit the provider publishes.
 *
 * Keyed by limit and window length together: one provider's limits share one 10080-minute window,
 * and another's one limit carries two windows of different lengths. The limit identifier is a
 * wire spelling and is never drawn; a row is named by the provider's label, or by its window
 * length where none was published, and a window the provider sent with no length by its label
 * alone. The percentage is clamped for display and the wire figure is
 * not, so over-consumption against a soft limit is still reported. A reading taken under an
 * older credential generation says so: a credential-home rebuild does not clear stored readings,
 * so such a row is true about the provider and behind this account.
 */
export function QuotaTable(props: { readonly rows: readonly AccountQuotaRow[] }): ReactNode {
  const clockLocale = useClockLocale();
  if (props.rows.length === 0) {
    return (
      <Nothing
        kind="empty"
        placement="inline"
        title="No quota reading has been stored for this account."
        detail={
          "A reading is recorded when a run spends against the account or " +
          "when a probe asks for one."
        }
      />
    );
  }
  return (
    <table className="meridian-accounts__quota">
      <thead>
        <tr>
          <th scope="col">Limit</th>
          <th scope="col">Window</th>
          <th scope="col">Used</th>
          <th scope="col">Resets</th>
          <th scope="col">Observed</th>
        </tr>
      </thead>
      <tbody>
        {props.rows.map(({ window, behindAccountGeneration }) => (
          <tr
            key={structuralKey([
              window.limitId,
              window.windowMins === undefined ? (window.label ?? "") : String(window.windowMins),
            ])}
          >
            <th scope="row">{window.label ?? <WindowLength window={window} />}</th>
            <td>
              <WindowLength window={window} />
            </td>
            <td>
              <progress
                className="meridian-accounts__quota-bar"
                max={UTILIZATION_BAR_FULL_SCALE}
                value={Math.min(window.usedPercent / 100, UTILIZATION_BAR_FULL_SCALE)}
              />
              <WirePercentFigure percent={window.usedPercent} />
            </td>
            <td>
              {window.resetsAt === undefined ? (
                <span className="meridian-settings-page__aside">Not published</span>
              ) : (
                <WireFigure
                  value={formatDateTime(window.resetsAt, clockLocale)}
                  hoverLabel={formatZonedDateTime(window.resetsAt, clockLocale)}
                />
              )}
            </td>
            <td>
              <WireFigure
                value={formatDateTime(window.observedAt, clockLocale)}
                hoverLabel={formatZonedDateTime(window.observedAt, clockLocale)}
              />{" "}
              <Chip label={codeWords(window.source)} />
              {behindAccountGeneration ? (
                <Chip label="Behind this account’s credential" tone="attention" glyph="alert" />
              ) : null}
            </td>
          </tr>
        ))}
      </tbody>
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
