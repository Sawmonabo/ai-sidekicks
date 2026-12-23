import type { ProviderReadiness } from "@ai-sidekicks/contracts/provider/account/record";
import type { ReactNode } from "react";

import { Chip } from "#renderer/components/Chip/Chip.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatDateTime, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { PROVIDER_READINESS_STATE_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";
import type { ProviderAccountProbeCall } from "../sign-in/flow.js";
import { AccountCheckNow } from "./Account/AccountCheckNow.js";

/** Show the service's readiness. Each sign-in or replacement token stays on its account row. */
export function ReadinessRow(props: {
  readonly readiness: ProviderReadiness;
  readonly hasAccounts: boolean;
  readonly requestRegistryRead: () => void;
  readonly probe: ProviderAccountProbeCall;
}): ReactNode {
  const { readiness } = props;
  const clockLocale = useClockLocale();
  const providerName = useProviderName(readiness.provider);
  return (
    <li className="meridian-accounts__readiness" data-provider={readiness.provider}>
      <span className="meridian-accounts__readiness-head">
        <Chip label={providerName} />
        <Chip
          label={
            readiness.state === "noAccount" && props.hasAccounts
              ? "No default account"
              : PROVIDER_READINESS_STATE_WORDS[readiness.state](providerName)
          }
          tone={readiness.state === "authenticated" ? "neutral" : "attention"}
        />
        {readiness.observedAt === undefined ? (
          <span className="meridian-settings-page__aside">
            No stored observation backs this entry
          </span>
        ) : (
          <>
            <span className="meridian-settings-page__aside">from the observation taken </span>
            <WireFigure
              value={formatDateTime(readiness.observedAt, clockLocale)}
              hoverLabel={formatZonedDateTime(readiness.observedAt, clockLocale)}
            />
          </>
        )}
      </span>
      {readiness.state !== "authenticated" && readiness.remedy.kind === "lookAgain" && (
        <AccountCheckNow
          key={readiness.remedy.accountId}
          accountId={readiness.remedy.accountId}
          probe={props.probe}
          onChecked={props.requestRegistryRead}
        />
      )}
    </li>
  );
}
