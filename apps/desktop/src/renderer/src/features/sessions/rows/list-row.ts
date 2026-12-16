import {
  sessionActivityAsOf,
  sessionActivityLapsesAt,
} from "@ai-sidekicks/contracts/session/activity";
import type { SessionActivity, SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import {
  MILLISECONDS_PER_HOUR,
  MILLISECONDS_PER_MINUTE,
  parseInstant,
} from "#renderer/lib/instant.js";
import { ageChangesAt, formatAge, formatCount } from "#renderer/lib/wire/figures.js";

/** The row's secondary fact, shown on hover and matched by the sessions search. */
export function sessionRowDetail(row: SessionListEntry): string | undefined {
  if (row.exchange !== undefined) {
    return `talking to ${row.exchange.peerName} · ${formatCount(row.exchange.messageCount)}`;
  }
  if (row.shape === "project") {
    return row.branch;
  }
  if (row.documentCount === undefined) {
    return undefined;
  }
  return row.documentCount === 1 ? "1 file" : `${formatCount(row.documentCount)} files`;
}

/** The daemon's status, aged to idle when renewal has stopped. */
export function drawnSessionActivityOf(
  row: SessionListEntry,
  nowMilliseconds: number,
): SessionActivity {
  return sessionActivityAsOf(row.activity, row.activityRenewedAt, nowMilliseconds);
}

/** While work runs, the row shows elapsed hours and minutes from its start. */
export function sessionRowAge(row: SessionListEntry, nowMilliseconds: number): string {
  const elapsed = workMilliseconds(row, nowMilliseconds);
  if (elapsed === undefined) {
    return formatAge(row.lastActivityAt, nowMilliseconds);
  }
  if (elapsed < MILLISECONDS_PER_HOUR) {
    return formatAge(row.workStartedAt!, nowMilliseconds);
  }
  const hours = formatCount(Math.floor(elapsed / MILLISECONDS_PER_HOUR));
  const minutes = Math.floor((elapsed % MILLISECONDS_PER_HOUR) / MILLISECONDS_PER_MINUTE);
  return minutes === 0 ? `${hours}h` : `${hours}h ${formatCount(minutes)}m`;
}

/** The next age or status change across the whole list. Infinity means no timer. */
export function sessionRowsChangeAt(
  rows: readonly SessionListEntry[],
  nowMilliseconds: number,
): number {
  let earliest = Number.POSITIVE_INFINITY;
  for (const row of rows) {
    const elapsed = workMilliseconds(row, nowMilliseconds);
    const ageChange =
      elapsed === undefined
        ? ageChangesAt(row.lastActivityAt, nowMilliseconds)
        : nowMilliseconds + MILLISECONDS_PER_MINUTE - (elapsed % MILLISECONDS_PER_MINUTE);
    const lapse = sessionActivityLapsesAt(row.activity, row.activityRenewedAt);
    earliest = Math.min(earliest, ageChange, lapse > nowMilliseconds ? lapse : Infinity);
  }
  return earliest;
}

function workMilliseconds(row: SessionListEntry, nowMilliseconds: number): number | undefined {
  if (
    row.workStartedAt === undefined ||
    drawnSessionActivityOf(row, nowMilliseconds) !== "running"
  ) {
    return undefined;
  }
  const start = parseInstant(row.workStartedAt).epochMilliseconds;
  return start === undefined ? undefined : Math.max(0, nowMilliseconds - start);
}
