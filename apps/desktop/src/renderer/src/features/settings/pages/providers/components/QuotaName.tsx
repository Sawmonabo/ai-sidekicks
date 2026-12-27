import type { ReactNode } from "react";

import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { MILLISECONDS_PER_DAY, MILLISECONDS_PER_MINUTE } from "#renderer/lib/instant.js";
import { formatDuration, formatWholeDuration } from "#renderer/lib/wire/figures.js";
import type { AccountQuotaRow } from "../quota-rows.js";

/** Name the same limit in its account row and the provider's closest-to-limit summary. */
export function QuotaName({ window }: { readonly window: AccountQuotaRow["window"] }): ReactNode {
  const { label, windowMins } = window;
  if (windowMins === undefined) return <span>{label}</span>;
  const duration = windowMins * MILLISECONDS_PER_MINUTE;
  const minutes = formatWholeDuration(windowMins, "minute");
  if (duration === 7 * MILLISECONDS_PER_DAY) {
    return (
      <HoverLabel text={minutes} textRole="description">
        <span>
          {label ? (
            <>
              Weekly · <span>{label}</span>
            </>
          ) : (
            "Weekly limit"
          )}
        </span>
      </HoverLabel>
    );
  }
  return (
    <>
      {label && (
        <>
          <span>{label}</span> ·{" "}
        </>
      )}
      <WireFigure value={formatDuration(duration)} hoverLabel={minutes} />
    </>
  );
}
