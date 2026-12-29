import type { ReactNode } from "react";

import {
  MILLISECONDS_PER_DAY,
  MILLISECONDS_PER_HOUR,
  MILLISECONDS_PER_MINUTE,
} from "#renderer/lib/instant.js";
import { formatWholeDuration, quantity } from "#renderer/lib/wire/figures.js";
import type { AccountQuotaRow } from "../quota-rows.js";

/** Name the same limit in its account row and the provider's closest-to-limit summary. */
export function QuotaName({ window }: { readonly window: AccountQuotaRow["window"] }): ReactNode {
  const { label, windowMins } = window;
  if (windowMins === undefined) return <span>{label}</span>;
  const duration = windowMins * MILLISECONDS_PER_MINUTE;
  const period =
    duration === 7 * MILLISECONDS_PER_DAY
      ? "Weekly"
      : duration % MILLISECONDS_PER_DAY === 0
        ? formatWholeDuration(duration / MILLISECONDS_PER_DAY, "day")
        : duration % MILLISECONDS_PER_HOUR === 0
          ? quantity(duration / MILLISECONDS_PER_HOUR, "hour")
          : formatWholeDuration(windowMins, "minute");
  return (
    <>
      {period}
      {label && (
        <>
          {" · "}
          <span>{label}</span>
        </>
      )}
    </>
  );
}
