import type {
  ProviderAccount,
  ProviderReadiness,
} from "@ai-sidekicks/contracts/provider/account/record";
import { useState, type ReactNode } from "react";

import { Chip } from "#renderer/components/Chip/Chip.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatDateTime, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { PROVIDER_READINESS_STATE_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";
import type { SecretsPlace } from "../secrets-place.js";
import type { ProviderAccountProbeCall, ProviderAccountRegisterCall } from "../sign-in/flow.js";
import { RegistrationOutcomeLine } from "./RegistrationOutcomeLine.js";
import { RemedyLine } from "./RemedyLine.js";

/**
 * One provider's readiness entry, and the single action its remedy names.
 *
 * The remedy is rendered, never computed: the daemon composes it at read time from the same
 * resolution the spawn path performs. An entry with no remedy is the authenticated one and
 * offers nothing; an undecided one says so through its look-again remedy, never as a failure.
 */
export function ReadinessRow(props: {
  readonly readiness: ProviderReadiness;
  readonly signIn: ReactNode;
  /** The account the remedy names, as the registry carries it, where it carries it. */
  readonly remedyAccount: ProviderAccount | undefined;
  readonly register: ProviderAccountRegisterCall;
  /** Asks for a fresh registry read once a fresh token is stored or the account was checked. */
  readonly requestRegistryRead: () => void;
  readonly probe: ProviderAccountProbeCall;
  /** Where the service keeps a pasted token, which a token remedy's field names. */
  readonly secretsPlace: SecretsPlace | undefined;
}): ReactNode {
  const { readiness } = props;
  // Keep the confirmation visible when a successful refresh removes the paste field.
  const [saved, setSaved] = useState<ProviderAccount>();
  const clockLocale = useClockLocale();
  const providerName = useProviderName(readiness.provider);
  return (
    <li className="meridian-accounts__readiness" data-provider={readiness.provider}>
      <span className="meridian-accounts__readiness-head">
        <Chip label={providerName} />
        <Chip
          label={PROVIDER_READINESS_STATE_WORDS[readiness.state](providerName)}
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
      {readiness.state === "authenticated" &&
        saved !== undefined &&
        readiness.resolvedAccountId === saved.accountId && (
          <RegistrationOutcomeLine
            outcome={{ kind: "registered", account: saved }}
            secretsPlace={props.secretsPlace}
          />
        )}
      {readiness.state !== "authenticated" && (
        <RemedyLine
          remedy={readiness.remedy}
          signIn={props.signIn}
          remedyAccount={props.remedyAccount}
          register={props.register}
          requestRegistryRead={props.requestRegistryRead}
          onTokenStored={(account) => {
            setSaved(account);
            props.requestRegistryRead();
          }}
          probe={props.probe}
          secretsPlace={props.secretsPlace}
        />
      )}
    </li>
  );
}
