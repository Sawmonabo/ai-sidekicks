import { decodeEventCursor } from "@ai-sidekicks/contracts/session/event-cursor";
import type { TranscriptSearchResponse } from "@ai-sidekicks/contracts/transcript/search";
import type { FindStepDirection } from "#renderer/lib/find.js";
import { stepFindMatch, type FindMatch, type FindResult } from "./matcher.js";

/** The current row and how many indexed rows precede it. The window counts its own rows. */
export interface FindWalk {
  readonly total: number;
  readonly before: number;
  readonly selected?: FindMatch;
  readonly isLocal?: boolean;
}

/** Number of matching rows older than the selection, across both sources, or -1 before a step. */
export function selectedIndex(walk: FindWalk, local: FindResult): number {
  const { selected } = walk;
  if (selected === undefined) return -1;
  const heldIndex = local.matches.findIndex((match) => match.rowId === selected.rowId);
  const preceding =
    heldIndex < 0
      ? local.matches.filter((match) => match.sequence < selected.sequence).length
      : heldIndex;
  return walk.before + local.firstHeldIndex + preceding;
}

/**
 * Merge the nearest indexed hit with the window's candidate. A recount includes the old position,
 * keeping it when still a match and otherwise taking its successor.
 */
export function walkToMatch(
  total: number,
  side: TranscriptSearchResponse,
  local: FindResult,
  selected: FindMatch | undefined,
  direction: FindStepDirection,
  recount: boolean,
): FindWalk | undefined {
  const forward = direction === "next";
  const hit = side.hits[0];
  const indexed =
    hit === undefined ? undefined : { rowId: hit.rowId, sequence: decodeEventCursor(hit.cursor) };
  const current = recount
    ? local.matches.find((match) => match.rowId === selected?.rowId)
    : undefined;
  const held = current ?? stepFindMatch(local, selected, direction)?.match;
  const isLocal =
    held !== undefined &&
    (current !== undefined ||
      selected === undefined ||
      (forward ? held.sequence > selected.sequence : held.sequence < selected.sequence)) &&
    (indexed === undefined ||
      (forward ? held.sequence < indexed.sequence : held.sequence > indexed.sequence));
  const match = isLocal ? held : indexed;
  if (match === undefined) return undefined;
  return {
    total,
    before: forward ? total - side.matchCount : side.matchCount - (isLocal ? 0 : 1),
    selected: { ...match },
    isLocal,
  };
}
