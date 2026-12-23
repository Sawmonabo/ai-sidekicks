import type { ProviderAccount } from "@ai-sidekicks/contracts/provider/account/record";
import type { ReactNode } from "react";

import { DerivedFigure } from "#renderer/components/DerivedFigure/DerivedFigure.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import {
  formatCount,
  formatDateTime,
  formatWholeDuration,
  formatZonedDateTime,
} from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { DefinitionGrid, type DefinitionGridEntry } from "../DefinitionGrid.js";
import { estimatedReloginDaysAfterSignIn } from "../../quota-rows.js";

/** Show the last sign-in and its estimated duration when the provider supplies both dates. */
export function AccountDetail(props: { readonly account: ProviderAccount }): ReactNode {
  const clockLocale = useClockLocale();
  const { account } = props;
  const entries: DefinitionGridEntry[] = [
    {
      key: "credentialGeneration",
      term: <span>Credential generation</span>,
      definition: (
        <WireFigure
          value={formatCount(account.credentialGeneration)}
          hoverLabel={String(account.credentialGeneration)}
        />
      ),
    },
  ];
  if (account.signedInAt !== null) {
    entries.push({
      key: "signedInAt",
      term: <span>Signed in</span>,
      definition: (
        <WireFigure
          value={formatDateTime(account.signedInAt, clockLocale)}
          hoverLabel={formatZonedDateTime(account.signedInAt, clockLocale)}
        />
      ),
    });
  }
  const horizonInDays =
    account.signedInAt === null || account.signInNeededAtEstimate === null
      ? undefined
      : estimatedReloginDaysAfterSignIn(account.signedInAt, account.signInNeededAtEstimate);
  if (horizonInDays !== undefined) {
    entries.push({
      key: "signInNeededAtEstimate",
      term: <span>Next sign-in</span>,
      definition: (
        <span>
          About <DerivedFigure text={formatWholeDuration(horizonInDays, "day")} /> after sign-in
        </span>
      ),
    });
  }
  return <DefinitionGrid entries={entries} />;
}
