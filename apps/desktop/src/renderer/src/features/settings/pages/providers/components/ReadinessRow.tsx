import type { ProviderReadiness } from "@ai-sidekicks/contracts/provider/account/record";
import type {
  ProviderInstallation,
  ProviderSection,
} from "@ai-sidekicks/contracts/provider/settings";
import type { ReactNode } from "react";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { PROVIDER_READINESS_STATE_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
import { formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { commandVersion, installationWords } from "../command/place.js";

/** A working command does not establish a login. Each place reports its own version. */
export function ReadinessRow({
  section,
  readiness,
  hasAccounts,
  state,
}: {
  readonly section: ProviderSection;
  readonly readiness: ProviderReadiness | undefined;
  readonly hasAccounts: boolean;
  readonly state: ProviderInstallation["state"] | undefined;
}): ReactNode {
  const clockLocale = useClockLocale();
  const first = section.places[0];
  const installation =
    first.place === undefined && first.installation?.state === "installed"
      ? first.installation
      : undefined;
  const status =
    readiness === undefined
      ? "Sign-in status unavailable"
      : readiness.state === "noAccount"
        ? hasAccounts
          ? "No default account"
          : "No account added"
        : PROVIDER_READINESS_STATE_WORDS[readiness.state](section.name);
  return (
    <p className="meridian-settings-page__row-description meridian-settings-provider__identity">
      {section.name}
      {installation !== undefined && (
        <>
          {" "}
          <WireFigure {...commandVersion(installation)} />
        </>
      )}
      {" · "}
      {installationWords(state)}
      {" · "}
      <span
        className={
          hasAccounts && readiness?.state !== "authenticated"
            ? "meridian-settings-provider__attention"
            : undefined
        }
        title={
          readiness?.observedAt === undefined
            ? undefined
            : `Last checked ${formatZonedDateTime(readiness.observedAt, clockLocale)}`
        }
      >
        {status}
      </span>
      {state === "installed" && !section.availableForNewSessions && " · Off for new sessions"}
    </p>
  );
}
