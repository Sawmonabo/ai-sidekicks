// The edges of the window a store holds of its session's log, and the ways they move besides the
// stream: a page read before the head grows it backward, a page read after a detached tail grows
// it forward, a page read at either end of the log takes the place of the whole window, a release
// lets go of rows far from where the person reads, and of stretches between rows it keeps, a page
// read inside such a stretch brings it back, a window no screen shows keeps only its newest rows,
// and a large body read in full takes the place of its size. Pure folds, so the store holds
// no arithmetic; `sequence-reconciler.ts` owns the stream's direction, and its
// vocabulary would call a row from beyond an edge a duplicate or a divergence.
//
// A page obeys three rules:
//   - Beyond its edge, or not at all. A row at or inside the span held is already the window's; a
//     second copy would put one row in the log twice. A page that overlaps was asked from the
//     wrong position, and merging the overlap would hide that.
//   - One row per sequence. A page repeating a sequence keeps its first row.
//   - In the page's order. The daemon answers oldest to newest, so its rows are used as they
//     arrived; sorting would be a second ordering of one log.
//
// Nothing here projects an entity from a row or moves the stream's cursor, which is what makes a
// page safe: a partition holds the newest state of each entity, and an older event's projector
// would replace a run's current state with an earlier one. A page does admit the run facts its
// reply served, which hold through the log position the reply was read at and so never replace
// newer ones. It advances the hue wheel, the waiting-on-person register and the standing events,
// since a recovered row is what it is worth to them, and the standing events keep the newest of
// each kind whatever order rows arrive in.

import type { EventCursor } from "@ai-sidekicks/contracts/session/id";
import type {
  TranscriptBodyReadResponse,
  TranscriptRunFacts,
} from "@ai-sidekicks/contracts/transcript/operations";

import { AgentHueAllocator } from "#renderer/styles/agent-hue.js";
import { projectedContentOf } from "./entities/projected-content.js";
import type { ProjectedSessionEvent } from "./entities/vocabulary.js";
import { markOmittedAccountMoves, showsAccountMove } from "./events/account-switch.js";
import { admitServedRunFacts } from "./events/run/facts.js";
import { WaitingOnPersonRegister } from "./waiting-on-person/register.js";
import { mergeStandingEvents } from "./standing-events.js";
import { admitToHueWheel } from "./hue-admission.js";
import { isReconcilableSequence, orderBatchBySequence } from "./sequence-reconciler.js";
import {
  CLOSED_WINDOW_EDGE,
  heldRowCursor,
  liveTailAfter,
  type ReleasedEventStretch,
  type SessionStoreState,
  type TranscriptWindowEdge,
  type TranscriptWindowTail,
} from "./state.js";

/** What one backward page added before a window's head, and what it could not. */
export interface EarlierWindowMerge {
  /** The log with the page's admitted rows in front of it, oldest first. */
  readonly transcript: readonly ProjectedSessionEvent[];
  /** Rows admitted at the head. */
  readonly admitted: number;
  /**
   * Rows refused for sitting at or above the window's oldest row. Counted so a caller seeing zero
   * admitted beside a non-zero overlap knows the page was asked from a position that is not the
   * window's head.
   */
  readonly refusedNotEarlier: number;
  /** Rows refused for repeating a sequence the page itself already carried. */
  readonly duplicates: number;
}

/** What one forward page added after a window's tail, and what it could not. */
export interface LaterWindowMerge {
  /** The log with the page's admitted rows after it, oldest first. */
  readonly transcript: readonly ProjectedSessionEvent[];
  /** Rows admitted at the tail. */
  readonly admitted: number;
  /**
   * Rows refused for sitting at or below the window's newest row, or for arriving while the tail
   * is live, which the stream extends itself.
   */
  readonly refusedNotLater: number;
  /** Rows refused for repeating a sequence the page itself already carried. */
  readonly duplicates: number;
}

/** What one page read at an end of the log put in place of the window. */
export interface LogEndPageMerge {
  /** The page's rows, oldest first, which are now the whole log the window holds. */
  readonly transcript: readonly ProjectedSessionEvent[];
  /** Rows admitted. */
  readonly admitted: number;
  /** Rows refused for repeating a sequence the page itself already carried. */
  readonly duplicates: number;
}

/** What one page read inside a released stretch brought back. */
export interface ReleasedStretchMerge {
  /** Rows admitted into the stretch. */
  readonly admitted: number;
  /** Rows refused for repeating a sequence the page itself already carried. */
  readonly duplicates: number;
}

/** A stretch to let go inside the window: every event strictly between two events it keeps. */
export interface ReleasedStretchBounds {
  readonly lastHeldCursorBefore: EventCursor;
  readonly firstHeldCursorAfter: EventCursor;
}

/**
 * Which way a page read inside a released stretch went: back from the event after it, or on from
 * the event before it.
 */
export type ReleasedStretchReadDirection = "backward" | "forward";

/**
 * One `transcript.read` window as a page fold takes it: its rows as app events, its far edge, and
 * the facts of the runs its rows name.
 */
export interface TranscriptWindowPage {
  /** The rows, oldest to newest as the reply ordered them. */
  readonly events: readonly ProjectedSessionEvent[];
  readonly edge: TranscriptWindowEdge;
  /** The facts of each run the rows name, folded by the daemon from the whole log. */
  readonly runs: readonly TranscriptRunFacts[];
}

/** Everything a page fold advances beside the state it answers with. */
export interface TranscriptPageDependencies {
  readonly sessionId: string;
  readonly hueAllocator: AgentHueAllocator;
  /** The register of what is still waiting on a person. Recovered rows advance it too. */
  readonly waitingOnPersonRegister: WaitingOnPersonRegister;
}

/** What one page did, and the state that records it. */
export interface TranscriptPageFold<Merge> {
  readonly merge: Merge;
  /** The state to commit, or `undefined` where the page moved nothing. */
  readonly nextState: SessionStoreState | undefined;
}

/**
 * Grow a log at its head with the rows a backward page carried. An empty log admits every row of
 * the page. The existing array is returned unchanged when nothing was admitted, so a consumer keyed
 * on the log's identity does not re-project.
 */
export function mergeEarlierWindow(
  transcript: readonly ProjectedSessionEvent[],
  earlier: readonly ProjectedSessionEvent[],
): EarlierWindowMerge {
  const headSequence = transcript[0]?.sequence;
  const { rows, refusedInside, duplicates } = rowsBeyondEdge(
    earlier,
    (sequence) => headSequence !== undefined && sequence >= headSequence,
  );
  return {
    transcript: rows.length === 0 ? transcript : withPageNotices([...rows, ...transcript], rows),
    admitted: rows.length,
    refusedNotEarlier: refusedInside,
    duplicates,
  };
}

/**
 * One backward page, from the rows it carried to the state a store commits. The head takes the
 * page's edge when the page admitted rows, or carried none, which is the walk reaching the log's
 * start; a page refused whole leaves it where it was. A foreign session is refused as on the
 * forward path, since a misrouted page would put another session's rows under this session's ids.
 */
export function foldEarlierWindowPage(
  current: SessionStoreState,
  page: TranscriptWindowPage,
  dependencies: TranscriptPageDependencies,
): TranscriptPageFold<EarlierWindowMerge> {
  const { events, edge } = page;
  const admissible = admissibleRows(events, dependencies.sessionId);
  const merge = mergeEarlierWindow(current.transcript, admissible);
  if (merge.admitted === 0 && events.length > 0) {
    return { merge, nextState: undefined };
  }
  // The admitted rows are the ones in front of the log.
  const recovered = merge.transcript.slice(0, merge.admitted);
  recoverRows(recovered, dependencies);
  return {
    merge,
    nextState: {
      ...current,
      partitions: admitServedRunFacts(current.partitions, page.runs),
      transcript: merge.transcript,
      transcriptHead: edge,
      standingEvents: mergeStandingEvents(current.standingEvents, recovered),
      revision: current.revision + 1,
    },
  };
}

/**
 * One forward page after a detached tail, from the rows it carried to the state a store commits.
 * The tail goes live again once nothing lies beyond the page or the window reaches what the stream
 * has delivered, since the stream extends it from there; otherwise it stays detached after its
 * newest row. A live tail takes no page.
 */
export function foldLaterWindowPage(
  current: SessionStoreState,
  page: TranscriptWindowPage,
  dependencies: TranscriptPageDependencies,
): TranscriptPageFold<LaterWindowMerge> {
  const { events, edge } = page;
  if (current.transcriptTail.following === "live") {
    return {
      merge: {
        transcript: current.transcript,
        admitted: 0,
        refusedNotLater: events.length,
        duplicates: 0,
      },
      nextState: undefined,
    };
  }
  const admissible = admissibleRows(events, dependencies.sessionId);
  const tailSequence = current.transcript.at(-1)?.sequence;
  const { rows, refusedInside, duplicates } = rowsBeyondEdge(
    admissible,
    (sequence) => tailSequence !== undefined && sequence <= tailSequence,
  );
  const merge: LaterWindowMerge = {
    transcript:
      rows.length === 0
        ? current.transcript
        : withPageNotices([...current.transcript, ...rows], rows),
    admitted: rows.length,
    refusedNotLater: refusedInside,
    duplicates,
  };
  if (merge.admitted === 0 && events.length > 0) {
    return { merge, nextState: undefined };
  }
  recoverRows(rows, dependencies);
  return {
    merge,
    nextState: {
      ...current,
      partitions: admitServedRunFacts(current.partitions, page.runs),
      transcript: merge.transcript,
      transcriptTail: tailAfterLaterPage(merge.transcript, edge, current.cursor),
      standingEvents: mergeStandingEvents(current.standingEvents, rows),
      revision: current.revision + 1,
    },
  };
}

/**
 * One page read at an end of the log, from the rows it carried to the state a store commits: the
 * page takes the place of the whole window. At the log's start the head closes and the tail is
 * read as after a forward page, live once nothing lies beyond the page or the page reaches what the
 * stream has delivered; at its end the head takes the page's own edge and the tail is live when
 * the page reaches what the stream has delivered, else detached after its newest row. A page that
 * carried rows and admitted none, all of another session, moves nothing.
 */
export function foldLogEndPage(
  current: SessionStoreState,
  page: TranscriptWindowPage,
  logEnd: "start" | "end",
  dependencies: TranscriptPageDependencies,
): TranscriptPageFold<LogEndPageMerge> {
  const { events, edge } = page;
  const { rows, duplicates } = rowsBeyondEdge(
    admissibleRows(events, dependencies.sessionId),
    () => false,
  );
  const merge: LogEndPageMerge = {
    transcript: markOmittedAccountMoves(rows, rows),
    admitted: rows.length,
    duplicates,
  };
  if (rows.length === 0 && events.length > 0) {
    return { merge, nextState: undefined };
  }
  recoverRows(rows, dependencies);
  return {
    merge,
    nextState: {
      ...current,
      partitions: admitServedRunFacts(current.partitions, page.runs),
      transcript: merge.transcript,
      releasedStretches: [],
      transcriptHead: logEnd === "start" ? CLOSED_WINDOW_EDGE : edge,
      transcriptTail:
        logEnd === "start"
          ? tailAfterLaterPage(rows, edge, current.cursor)
          : tailReachingStream(rows, current.cursor),
      standingEvents: mergeStandingEvents(current.standingEvents, rows),
      revision: current.revision + 1,
    },
  };
}

/**
 * The state with every row outside `[firstKeptCursor, lastKeptCursor]` let go, and every row
 * strictly inside each of `releasedBetween`, each edge that moved recording the read that brings
 * its rows back and each stretch recorded the same way, or `undefined` when nothing was let go. A
 * cursor the window no longer holds, as after a read replaced it, lets go of nothing. Letting go
 * past the newest row detaches the tail.
 */
export function releaseOutsideKept(
  current: SessionStoreState,
  firstKeptCursor: EventCursor,
  lastKeptCursor: EventCursor,
  releasedBetween: readonly ReleasedStretchBounds[] = [],
): SessionStoreState | undefined {
  const { transcript } = current;
  const firstKept = transcript.findIndex((row) => row.cursor === firstKeptCursor);
  const lastKept = transcript.findLastIndex((row) => row.cursor === lastKeptCursor);
  if (firstKept === -1 || lastKept < firstKept) {
    return undefined;
  }
  const stretches = releasedBetween.flatMap((bounds) => {
    const before = transcript.findIndex((row) => row.cursor === bounds.lastHeldCursorBefore);
    const after = transcript.findIndex((row) => row.cursor === bounds.firstHeldCursorAfter);
    return before >= firstKept && after <= lastKept && after > before + 1
      ? [{ before, after }]
      : [];
  });
  const releasesHead = firstKept > 0;
  const releasesTail = lastKept < transcript.length - 1;
  if (!releasesHead && !releasesTail && stretches.length === 0) {
    return undefined;
  }
  const kept = transcript
    .slice(firstKept, lastKept + 1)
    .filter((_row, offset) =>
      stretches.every(
        ({ before, after }) => firstKept + offset <= before || firstKept + offset >= after,
      ),
    );
  return {
    ...current,
    transcript: kept,
    releasedStretches: releasedStretchesHeldIn(
      [
        ...current.releasedStretches,
        ...stretches.map(({ before, after }) => ({
          lastHeldSequenceBefore: transcript[before]!.sequence,
          firstHeldCursorAfter: heldRowCursor(transcript[after]!),
        })),
      ],
      kept,
    ),
    // A backward read answers the rows at or before its cursor, so the head names the newest row
    // let go there; a forward read answers the rows after its cursor, so the tail names the
    // newest row kept.
    transcriptHead: releasesHead
      ? { cursor: heldRowCursor(transcript[firstKept - 1]!), hasMore: true }
      : current.transcriptHead,
    transcriptTail: releasesTail
      ? { cursor: heldRowCursor(transcript[lastKept]!), hasMore: true, following: "detached" }
      : current.transcriptTail,
    revision: current.revision + 1,
  };
}

/**
 * The state holding only the window's newest `rowLimit` rows, or `undefined` when it holds no more.
 * The head records the read that brings the rest back, and the tail detaches after the newest row
 * kept, so the stream stops growing the window and a forward read takes up what it sends.
 */
export function releaseBeyondNewest(
  current: SessionStoreState,
  rowLimit: number,
): SessionStoreState | undefined {
  const { transcript } = current;
  const firstKept = transcript.length - rowLimit;
  if (firstKept <= 0) {
    return undefined;
  }
  const kept = transcript.slice(firstKept);
  return {
    ...current,
    transcript: kept,
    releasedStretches: releasedStretchesHeldIn(current.releasedStretches, kept),
    transcriptHead: { cursor: heldRowCursor(transcript[firstKept - 1]!), hasMore: true },
    transcriptTail:
      current.transcriptTail.following === "detached"
        ? current.transcriptTail
        : { cursor: heldRowCursor(transcript.at(-1)!), hasMore: true, following: "detached" },
    revision: current.revision + 1,
  };
}

/**
 * One page read inside `stretch`, from the rows it carried to the state a store commits: the rows
 * strictly inside the stretch join the log between the two events that bound it, and the stretch
 * shrinks to what the page did not reach, or goes once the page reached its other end or the log
 * has nothing past the page. A stretch the window no longer records, or a page that admitted
 * nothing and reached nothing, moves nothing.
 */
export function foldReleasedStretchPage(
  current: SessionStoreState,
  stretch: ReleasedEventStretch,
  direction: ReleasedStretchReadDirection,
  page: TranscriptWindowPage,
  dependencies: TranscriptPageDependencies,
): TranscriptPageFold<ReleasedStretchMerge> {
  const { transcript, releasedStretches } = current;
  const stretchAt = releasedStretches.findIndex(
    (held) =>
      held.lastHeldSequenceBefore === stretch.lastHeldSequenceBefore &&
      held.firstHeldCursorAfter === stretch.firstHeldCursorAfter,
  );
  const after = transcript.findIndex((row) => row.cursor === stretch.firstHeldCursorAfter);
  const upperSequence = transcript[after]?.sequence;
  if (stretchAt === -1 || upperSequence === undefined) {
    return { merge: { admitted: 0, duplicates: 0 }, nextState: undefined };
  }
  const lowerSequence = stretch.lastHeldSequenceBefore;
  const admissible = admissibleRows(page.events, dependencies.sessionId);
  const { rows, duplicates } = rowsBeyondEdge(
    admissible,
    (sequence) => sequence <= lowerSequence || sequence >= upperSequence,
  );
  const isReached =
    !page.edge.hasMore ||
    admissible.some((event) =>
      direction === "backward" ? event.sequence <= lowerSequence : event.sequence >= upperSequence,
    );
  const merge: ReleasedStretchMerge = { admitted: rows.length, duplicates };
  const nearestRow = direction === "backward" ? rows[0] : rows.at(-1);
  if (nearestRow === undefined && !isReached) {
    return { merge, nextState: undefined };
  }
  const remaining: readonly ReleasedEventStretch[] =
    isReached || nearestRow === undefined
      ? []
      : [
          direction === "backward"
            ? {
                lastHeldSequenceBefore: lowerSequence,
                firstHeldCursorAfter: heldRowCursor(nearestRow),
              }
            : {
                lastHeldSequenceBefore: nearestRow.sequence,
                firstHeldCursorAfter: stretch.firstHeldCursorAfter,
              },
        ];
  recoverRows(rows, dependencies);
  return {
    merge,
    nextState: {
      ...current,
      partitions: admitServedRunFacts(current.partitions, page.runs),
      transcript: withPageNotices(
        [...transcript.slice(0, after), ...rows, ...transcript.slice(after)],
        rows,
      ),
      releasedStretches: releasedStretches.toSpliced(stretchAt, 1, ...remaining),
      standingEvents: mergeStandingEvents(current.standingEvents, rows),
      revision: current.revision + 1,
    },
  };
}

/**
 * The stretches of `stretches` whose two bounding events `transcript` still holds, oldest first:
 * one whose bound was let go lies past an edge or inside a wider stretch, which records it.
 */
export function releasedStretchesHeldIn(
  stretches: readonly ReleasedEventStretch[],
  transcript: readonly ProjectedSessionEvent[],
): readonly ReleasedEventStretch[] {
  if (stretches.length === 0) {
    return stretches;
  }
  const heldSequences = new Set(transcript.map((row) => row.sequence));
  const heldCursors = new Set(transcript.map((row) => heldRowCursor(row)));
  return stretches
    .filter(
      (stretch) =>
        heldSequences.has(stretch.lastHeldSequenceBefore) &&
        heldCursors.has(stretch.firstHeldCursorAfter),
    )
    .toSorted((left, right) => left.lastHeldSequenceBefore - right.lastHeldSequenceBefore);
}

/**
 * The state with the held event `eventId`'s large body replaced by `body`, the body read in full
 * and held packed, or `undefined` when the window no longer holds that event or holds it with no
 * large body.
 */
export function admitFullBody(
  current: SessionStoreState,
  eventId: string,
  body: TranscriptBodyReadResponse,
): SessionStoreState | undefined {
  const { transcript } = current;
  const index = transcript.findIndex((event) => event.id === eventId);
  const event = transcript[index];
  if (event?.content?.status !== "large") {
    return undefined;
  }
  return {
    ...current,
    transcript: transcript.with(index, { ...event, content: projectedContentOf(body) }),
    revision: current.revision + 1,
  };
}

// A page may carry the refusal of a held landing, or a landing whose refusal is already held.
function withPageNotices(
  transcript: readonly ProjectedSessionEvent[],
  rows: readonly ProjectedSessionEvent[],
): readonly ProjectedSessionEvent[] {
  return markOmittedAccountMoves(transcript, rows.some(showsAccountMove) ? transcript : rows);
}

/** The rows a page may offer this session, in sequence order. */
function admissibleRows(
  events: readonly ProjectedSessionEvent[],
  sessionId: string,
): ProjectedSessionEvent[] {
  return orderBatchBySequence(
    events.filter(
      (event) => event.sessionId === sessionId && isReconcilableSequence(event.sequence),
    ),
  );
}

/** The rows of a page that lie beyond the edge, one per sequence, and what was refused. */
function rowsBeyondEdge(
  page: readonly ProjectedSessionEvent[],
  isInsideWindow: (sequence: number) => boolean,
): {
  readonly rows: readonly ProjectedSessionEvent[];
  readonly refusedInside: number;
  readonly duplicates: number;
} {
  const admittedSequences = new Set<number>();
  const rows: ProjectedSessionEvent[] = [];
  let refusedInside = 0;
  let duplicates = 0;
  for (const event of page) {
    if (isInsideWindow(event.sequence)) {
      refusedInside += 1;
      continue;
    }
    if (admittedSequences.has(event.sequence)) {
      duplicates += 1;
      continue;
    }
    admittedSequences.add(event.sequence);
    rows.push(event);
  }
  return { rows, refusedInside, duplicates };
}

/** Advance the hue wheel and the register by the rows a page admitted, in any order. */
function recoverRows(
  rows: readonly ProjectedSessionEvent[],
  dependencies: TranscriptPageDependencies,
): void {
  for (const event of rows) {
    admitToHueWheel(dependencies.hueAllocator, event);
  }
  dependencies.waitingOnPersonRegister.admit(rows);
}

/**
 * The tail after a forward page: live once the daemon holds nothing beyond the page or the window
 * reaches the stream's cursor, else detached after its newest row.
 */
function tailAfterLaterPage(
  transcript: readonly ProjectedSessionEvent[],
  edge: TranscriptWindowEdge,
  streamCursor: number,
): TranscriptWindowTail {
  return edge.hasMore ? tailReachingStream(transcript, streamCursor) : liveTailAfter(transcript);
}

/**
 * The tail of a window the daemon may hold more after: live once its newest row reaches the
 * stream's cursor, else detached after that row.
 */
function tailReachingStream(
  transcript: readonly ProjectedSessionEvent[],
  streamCursor: number,
): TranscriptWindowTail {
  const newest = transcript.at(-1);
  if (newest === undefined || newest.sequence >= streamCursor) {
    return liveTailAfter(transcript);
  }
  return { cursor: heldRowCursor(newest), hasMore: true, following: "detached" };
}
