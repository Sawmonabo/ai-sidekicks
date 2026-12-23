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

/**
 * How old an observation has to be before the row says so.
 *
 * A presentation threshold only: the timestamp renders either way, and crossing this line
 * changes the chip's tone so a fortnight-old reading does not read as current.
 */
const STALE_OBSERVATION_DAYS = 14;

const LOGIN_NOTICE_DAYS = 7;
const LOGIN_WARNING_DAYS = 3;

/**
 * One registry row: what the account is named by, the provider, how it is charged, whether it
 * is the default, and the health reading with the moment it was taken. Pressing it selects the
 * account, and the caller makes a press on an account the mark is not on do what `Set as default`
 * does.
 *
 * The health reading is a stored observation, not a claim of authentication, so the row says
 * what the last look found. An account never observed has `healthObservedAt: null`, which
 * renders as its own sentence.
 */
export function AccountRow(props: {
  readonly account: ListedProviderAccount;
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
      {...settingsControlAnchor({ id: account.accountId, label: account.label })}
      aria-current={selected ? "true" : undefined}
      onClick={() => {
        onSelect(account);
      }}
    >
      <span className="meridian-accounts__identity">{account.label}</span>
      <span className="meridian-accounts__row-chips">
        <Chip label={providerName} />
        {/* The billing-mode label beside every money figure, so plan-included usage is never
            presented as billed currency; it rides the row because quota figures are read from
            here down. */}
        <Chip label={BILLING_MODE_WORDS[account.billingMode]} />
        {account.isDefault ? <Chip label="Default" tone="accent" glyph="check" /> : null}
        <Chip
          label={PROVIDER_READINESS_STATE_WORDS[account.healthState](providerName)}
          tone={account.healthState === "authenticated" && !isStale ? "neutral" : "attention"}
        />
      </span>
      <span className="meridian-accounts__row-observed">
        {account.healthObservedAt === null ? (
          <span className="meridian-settings-page__aside">Last checked · Not known</span>
        ) : (
          <>
            <span className="meridian-settings-page__aside">Last checked </span>
            <WireFigure
              value={formatRelativeTime(account.healthObservedAt, nowMilliseconds)}
              hoverLabel={formatZonedDateTime(account.healthObservedAt, clockLocale)}
            />
          </>
        )}
        {!hasPastedCredential(account) && (
          <>
            <span className="meridian-settings-page__aside">· last refreshed</span>
            {account.lastRefreshObservedAt === null ? (
              "Not known"
            ) : (
              <WireFigure
                value={formatRelativeTime(account.lastRefreshObservedAt, nowMilliseconds)}
                hoverLabel={formatZonedDateTime(account.lastRefreshObservedAt, clockLocale)}
              />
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
      <span className="meridian-settings-page__aside">
        {days > 0
          ? "· sign-in expected to last until about"
          : "· sign-in was expected to last until about"}
      </span>
      <WireFigure
        value={formatDate(expectedAt, clockLocale, "monthDay")}
        hoverLabel={formatZonedDateTime(expectedAt, clockLocale)}
      />
      {days > 0 && days <= LOGIN_NOTICE_DAYS && (
        <Chip
          label={`Login expires in about ${formatWholeDuration(days, "day")}`}
          tone={days <= LOGIN_WARNING_DAYS ? "attention" : "neutral"}
        />
      )}
    </>
  );
}
