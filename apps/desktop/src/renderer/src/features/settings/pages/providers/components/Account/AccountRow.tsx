import type { ReactNode } from "react";

import { Chip } from "#renderer/components/Chip/Chip.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { useDeadlineWake } from "#renderer/hooks/useDeadlineWake.js";
import { MILLISECONDS_PER_DAY, parseInstant } from "#renderer/lib/instant.js";
import {
  formatDate,
  formatRelativeTime,
  formatWholeDuration,
  formatZonedDateTime,
} from "#renderer/lib/wire/figures.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import {
  BILLING_MODE_WORDS,
  PROVIDER_READINESS_STATE_WORDS,
} from "#renderer/lib/provider-accounts/sentences.js";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";
import { observationAgeInDays } from "../../quota-rows.js";
import { hasPastedCredential } from "../../account-readout.js";

// Older readings get a warning even if the last check succeeded.
const STALE_OBSERVATION_DAYS = 14;

const LOGIN_NOTICE_DAYS = 7;
const LOGIN_WARNING_DAYS = 3;

/** Pressing an account selects it and moves the default. Its controls stay independent. */
export function AccountRow(props: {
  readonly account: ListedProviderAccount;
  readonly controlId: string;
  readonly selected: boolean;
  readonly nowMilliseconds: number;
  readonly onSelect: (account: ListedProviderAccount) => void;
}): ReactNode {
  const { account, selected, nowMilliseconds, onSelect } = props;
  const clockLocale = useClockLocale();
  const providerName = useProviderName(account.provider);
  const ageInDays =
    account.healthObservedAt === null
      ? undefined
      : observationAgeInDays(account.healthObservedAt, nowMilliseconds);
  const isStale = ageInDays !== undefined && ageInDays >= STALE_OBSERVATION_DAYS;
  return (
    <button
      type="button"
      className="meridian-accounts__row"
      {...settingsControlAnchor({ id: props.controlId, label: account.label })}
      aria-current={selected ? "true" : undefined}
      onClick={() => {
        onSelect(account);
      }}
    >
      <span className="meridian-accounts__identity">{account.label}</span>
      {account.billingMode !== "unknown" && (
        <Chip label={BILLING_MODE_WORDS[account.billingMode]} />
      )}
      {account.isDefault && <Chip label="Default" tone="accent" glyph="check" />}
      <span className="meridian-accounts__row-observed">
        <span
          className={
            account.healthState !== "authenticated" || isStale
              ? "meridian-settings-provider__attention"
              : undefined
          }
        >
          {PROVIDER_READINESS_STATE_WORDS[account.healthState](providerName)}
        </span>
        {" · "}
        {account.healthObservedAt === null ? (
          "Last check unknown"
        ) : (
          <>
            Last checked{" "}
            <WireFigure
              value={formatRelativeTime(account.healthObservedAt, nowMilliseconds)}
              hoverLabel={formatZonedDateTime(account.healthObservedAt, clockLocale)}
            />
          </>
        )}
        {!hasPastedCredential(account) && (
          <>
            {account.lastRefreshObservedAt !== null && (
              <>
                {" · Last refreshed "}
                <WireFigure
                  value={formatRelativeTime(account.lastRefreshObservedAt, nowMilliseconds)}
                  hoverLabel={formatZonedDateTime(account.lastRefreshObservedAt, clockLocale)}
                />
              </>
            )}
            {account.healthState === "authenticated" && account.signInNeededAtEstimate !== null && (
              <LoginEstimate
                key={account.signInNeededAtEstimate}
                expectedAt={account.signInNeededAtEstimate}
              />
            )}
          </>
        )}
      </span>
    </button>
  );
}

// Only the provider can report an expired login. Crossing the estimate ends the countdown.
function LoginEstimate({ expectedAt }: { readonly expectedAt: string }): ReactNode {
  const clock = useClock();
  const clockLocale = useClockLocale();
  const expected = parseInstant(expectedAt);
  const deadlines =
    expected.kind === "malformed"
      ? []
      : Array.from(
          { length: LOGIN_NOTICE_DAYS + 1 },
          (_, days) => expected.epochMilliseconds - days * MILLISECONDS_PER_DAY,
        );
  const now = useDeadlineWake(clock, deadlines);
  if (expected.kind === "malformed") return null;
  const days = Math.ceil((expected.epochMilliseconds - now) / MILLISECONDS_PER_DAY);
  return (
    <>
      {days > 0 ? " · Sign-in expected until " : " · Sign-in was expected until "}
      <WireFigure
        value={formatDate(expectedAt, clockLocale, "monthDay")}
        hoverLabel={formatZonedDateTime(expectedAt, clockLocale)}
      />
      {days > 0 && days <= LOGIN_NOTICE_DAYS && (
        <>
          {" "}
          <Chip
            label={`Login expires in about ${formatWholeDuration(days, "day")}`}
            tone={days <= LOGIN_WARNING_DAYS ? "attention" : "neutral"}
          />
        </>
      )}
    </>
  );
}
