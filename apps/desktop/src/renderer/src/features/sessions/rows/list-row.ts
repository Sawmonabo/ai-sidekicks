import {
  sessionActivityAsOf,
  sessionActivityLapsesAt,
} from "@ai-sidekicks/contracts/session/activity";
import type { SessionActivity, SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import {
  MILLISECONDS_PER_HOUR,
  MILLISECONDS_PER_MINUTE,
  parseInstant,
  wholeSecondAtOrAfter,
} from "#renderer/lib/instant.js";
import { ageChangesAt, formatAge, formatCount } from "#renderer/lib/wire/figures.js";
import { sessionNotesLabel } from "#renderer/store/session/directory/display-title.js";

/** The row's secondary fact, shown on hover and matched by the sessions search. */
export function sessionRowDetail(row: SessionListEntry, showCounts = true): string | undefined {
  if (row.exchange !== undefined) {
    const count = showCounts ? ` · ${formatCount(row.exchange.messageCount)}` : "";
    return `talking to ${row.exchange.peerName}${count}`;
  }
  return row.shape === "project" ? row.branch : sessionNotesLabel(row, showCounts);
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

/** A drawn session shows its age and status. A group's rows contribute only
 * status lapses to the group's dot, even if it has thousands of hidden sessions. */
export function sessionRowsChangeAt(
  rows: readonly (SessionListEntry | readonly SessionListEntry[])[],
  nowMilliseconds: number,
): number {
  let earliest = Number.POSITIVE_INFINITY;
  function includeLapse(row: SessionListEntry): void {
    const lapse = sessionActivityLapsesAt(row.activity, row.activityRenewedAt);
    if (lapse > nowMilliseconds) earliest = Math.min(earliest, lapse);
  }
  for (const row of rows) {
    if (!("sessionId" in row)) {
      for (const member of row) includeLapse(member);
      continue;
    }
    includeLapse(row);
    const elapsed = workMilliseconds(row, nowMilliseconds);
    const ageChange =
      elapsed === undefined
        ? ageChangesAt(row.lastActivityAt, nowMilliseconds)
        : nowMilliseconds + MILLISECONDS_PER_MINUTE - (elapsed % MILLISECONDS_PER_MINUTE);
    earliest = Math.min(earliest, wholeSecondAtOrAfter(ageChange));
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
