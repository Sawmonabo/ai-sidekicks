import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import type { ProviderReadiness } from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { ReactNode } from "react";
import { PROVIDER_READINESS_STATE_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
import { formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { type installationState, installationWords } from "../command/place.js";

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
  readonly state: ReturnType<typeof installationState>;
}): ReactNode {
  const clockLocale = useClockLocale();
  // The account section owns the first read, any refusal and the empty-list guidance.
  const status =
    !hasAccounts && (readiness === undefined || readiness.state === "noAccount")
      ? undefined
      : readiness === undefined
        ? "Sign-in status unavailable"
        : readiness.state === "noAccount"
          ? "No default account"
          : PROVIDER_READINESS_STATE_WORDS[readiness.state](section.name);
  return (
    <div className="meridian-settings-provider__identity">
      <h3 className="meridian-settings-provider__title">{section.name}</h3>
      <span
        className="meridian-settings-provider__installation"
        data-installed={state === "installed"}
      >
        {installationWords(state)}
      </span>
      {status !== undefined && (
        <>
          {" · "}
          <HoverLabel
            textRole="description"
            text={
              readiness?.observedAt === undefined
                ? undefined
                : `Last checked ${formatZonedDateTime(readiness.observedAt, clockLocale)}`
            }
          >
            <span
              className={
                hasAccounts && readiness?.state !== "authenticated"
                  ? "meridian-settings-provider__attention"
                  : undefined
              }
            >
              {status}
            </span>
          </HoverLabel>
        </>
      )}
      {state === "installed" && !section.availableForNewSessions && " · Off for new sessions"}
    </div>
  );
}
