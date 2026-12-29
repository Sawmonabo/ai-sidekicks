import "./AccountRow.css";

import type { ReactNode } from "react";

import { Chip } from "#renderer/components/Chip/Chip.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { MILLISECONDS_PER_DAY, parseInstant, wholeSecondAtOrAfter } from "#renderer/lib/instant.js";
import {
  formatDate,
  formatRelativeTime,
  formatWholeDuration,
  formatZonedDateTime,
} from "#renderer/lib/wire/figures.js";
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
  const identity = account.displayLabel ?? account.observedAccountEmail;
  const primary = identity && account.label.startsWith(identity) ? identity : account.label;
  const clockLocale = useClockLocale();
  const providerName = useProviderName(account.provider);
  const { refreshedAt, expectedAt } = signInTimes(account);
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
      <span className="meridian-accounts__identity">
        <strong>{primary}</strong>
        {account.label.slice(primary.length)}
      </span>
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
            {refreshedAt === account.healthObservedAt ? "Checked and refreshed " : "Checked "}
            <WireFigure
              value={formatRelativeTime(account.healthObservedAt, nowMilliseconds)}
              hoverLabel={formatZonedDateTime(account.healthObservedAt, clockLocale)}
            />
          </>
        )}
        {refreshedAt !== null && refreshedAt !== account.healthObservedAt && (
          <>
            {" · Refreshed "}
            <WireFigure
              value={formatRelativeTime(refreshedAt, nowMilliseconds)}
              hoverLabel={formatZonedDateTime(refreshedAt, clockLocale)}
            />
          </>
        )}
        {expectedAt !== null && <LoginEstimate expectedAt={expectedAt} now={nowMilliseconds} />}
      </span>
    </button>
  );
}

/** Visible ages and threshold changes across all rows, independent of the usage read. */
export function accountRowTimes(accounts: readonly ListedProviderAccount[]): {
  readonly stamps: readonly string[];
  readonly deadlines: readonly number[];
} {
  const stamps: string[] = [];
  const deadlines: number[] = [];
  for (const account of accounts) {
    if (account.healthObservedAt !== null) {
      stamps.push(account.healthObservedAt);
      const observed = parseInstant(account.healthObservedAt);
      if (account.healthState === "authenticated" && observed.kind === "instant") {
        deadlines.push(
          wholeSecondAtOrAfter(
            observed.epochMilliseconds + STALE_OBSERVATION_DAYS * MILLISECONDS_PER_DAY,
          ),
        );
      }
    }
    const { refreshedAt, expectedAt } = signInTimes(account);
    if (refreshedAt !== null) stamps.push(refreshedAt);
    if (expectedAt === null) continue;
    const expected = parseInstant(expectedAt);
    if (expected.kind === "instant") {
      for (let days = 0; days <= LOGIN_NOTICE_DAYS; days += 1) {
        deadlines.push(expected.epochMilliseconds - days * MILLISECONDS_PER_DAY);
      }
    }
  }
  return { stamps, deadlines };
}

function signInTimes(account: ListedProviderAccount): {
  readonly refreshedAt: string | null;
  readonly expectedAt: string | null;
} {
  if (hasPastedCredential(account)) return { refreshedAt: null, expectedAt: null };
  return {
    refreshedAt: account.lastRefreshObservedAt,
    expectedAt: account.healthState === "authenticated" ? account.signInNeededAtEstimate : null,
  };
}

// Only the provider can report an expired login. Crossing the estimate ends the countdown.
function LoginEstimate({
  expectedAt,
  now,
}: {
  readonly expectedAt: string;
  readonly now: number;
}): ReactNode {
  const clockLocale = useClockLocale();
  const expected = parseInstant(expectedAt);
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
