import type { ProviderReadiness } from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { ReactNode } from "react";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { PROVIDER_READINESS_STATE_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
import { formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";

/** Show installation and sign-in separately. A working command does not establish a login. */
export function ReadinessRow({
  section,
  readiness,
  hasAccounts,
  installed,
}: {
  readonly section: ProviderSection;
  readonly readiness: ProviderReadiness | undefined;
  readonly hasAccounts: boolean;
  readonly installed: boolean;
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
          : "Not signed in"
        : PROVIDER_READINESS_STATE_WORDS[readiness.state](section.name);
  return (
    <div className="meridian-settings-provider__identity">
      <div className="meridian-settings-provider__title">
        <h3>{section.name}</h3>
        {installation !== undefined && (
          <WireFigure
            value={installation.parsedVersion ?? installation.rawVersion}
            hoverLabel={
              installation.parsedVersion === undefined ? undefined : installation.rawVersion
            }
          />
        )}
      </div>
      <div>
        {installed && "Installed · "}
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
        {installed && !section.availableForNewSessions && " · Off for new sessions"}
      </div>
    </div>
  );
}
