// Keep one page per child, carrying the continuation and file tokens returned with that page.

import type { EventCursor } from "@ai-sidekicks/contracts/session/id";
import { withEventFileRefs } from "#renderer/services/daemon/session/event/payload.js";
import { readTranscriptReadRowAsEvent } from "#renderer/services/daemon/transcript/page.js";
import type { ProjectedSessionEvent } from "#renderer/store/session/entities/vocabulary.js";
import type { RunId } from "@ai-sidekicks/contracts/run/id";
import type { TranscriptChildRunExpandResponse } from "@ai-sidekicks/contracts/transcript/operations";

import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { type PlatformBridge } from "#renderer/services/platform/bridge.js";
import { type Refusal } from "#renderer/lib/refusal/contract.js";
import { ReadScope } from "#renderer/lib/reads/scope.js";

/**
 * Where one child run's expansion has got to. `expand-failed` is a state, not an absence: the
 * summary is still drawn and the row says the expansion is incomplete.
 */
export type ChildRunExpansionStatus = "summarized" | "expanding" | "expanded" | "expand-failed";

/** One child run's expansion, as a view reads it. */
export interface ChildRunExpansion {
  readonly status: ChildRunExpansionStatus;
  /** The page and any later queue outcomes for its messages, in log order. */
  readonly entries: readonly ProjectedSessionEvent[];
  /** Prior runs of this native helper represented on this page. */
  readonly earlierRunIds: readonly RunId[];
  readonly joinedThrough: EventCursor | undefined;
  readonly afterCursor: EventCursor | undefined;
  readonly nextCursor: EventCursor | undefined;
  /** Whether the daemon has more entries than this expansion read. */
  readonly hasUnreadEntries: boolean;
  /** Why the expansion failed, on the `expand-failed` arm only. */
  readonly refusal: Refusal | undefined;
  /** A refused continuation can differ from the page still on screen. */
  readonly retryAfterCursor?: EventCursor | undefined;
}

/** The state a child run starts in: summarized, with nothing read and nothing wrong. */
export const CHILD_RUN_SUMMARIZED: ChildRunExpansion = {
  status: "summarized",
  earlierRunIds: [],
  entries: [],
  joinedThrough: undefined,
  afterCursor: undefined,
  nextCursor: undefined,
  hasUnreadEntries: false,
  refusal: undefined,
};

/**
 * What one mounted transcript offers for a child-run summary row.
 */
export interface ChildRunDisclosure {
  readonly expansionFor: (childRunId: RunId) => ChildRunExpansion;
  /** Read one page at the start or following the daemon's continuation. */
  readonly readPage: (childRunId: RunId, afterCursor?: EventCursor) => void;
}

/**
 * Every child run's expansion in one session. A class because its acts must refuse without the
 * caller remembering the fallback rule.
 *
 * Each child run has its own read line: a shared one would let the second press abort the first
 * child's read and leave that row saying "expanding" for good. The lines end together through
 * {@link abandonReads}, which `useChildRunDisclosure` hands its holder as the disposal.
 */
export class ChildRunExpansionState {
  readonly #byChildRunId = new Map<RunId, ChildRunExpansion>();
  readonly #readLineByChildRunId = new Map<RunId, ReadScope>();
  #isAbandoned = false;

  /** One child run's expansion. Summarized until something asks otherwise. */
  public expansionFor(childRunId: RunId): ChildRunExpansion {
    return this.#byChildRunId.get(childRunId) ?? CHILD_RUN_SUMMARIZED;
  }

  /** Every child run this session has expanded or tried to. */
  public get trackedChildRunIds(): ReadonlySet<RunId> {
    return new Set(this.#byChildRunId.keys());
  }

  /** Whether every read line here is over. True once and never false again. */
  public get isAbandoned(): boolean {
    return this.#isAbandoned;
  }

  /**
   * End every read line: outstanding expansions stop and no later one is live. Expansions are
   * left as they stand; the holder sees `isAbandoned` and mints a fresh object.
   */
  public abandonReads(): void {
    this.#isAbandoned = true;
    for (const readLine of this.#readLineByChildRunId.values()) {
      readLine.abandon();
    }
  }

  /**
   * Ask the daemon for one child run's entries.
   *
   * Single-flight per child run: a second press while one is in flight returns the state
   * already on screen, since two expansions of one child would race to write its state.
   * A failure never clears `entries`, so a failed re-expansion keeps earlier rows and marks
   * them incomplete. An abandoned expansion restores the state its press replaced, so a row
   * is never frozen at `expanding`.
   */
  public async expand(
    bridge: PlatformBridge,
    childRunId: RunId,
    afterCursor?: EventCursor,
  ): Promise<ChildRunExpansion> {
    const held = this.expansionFor(childRunId);
    // The in-flight fact is the `expanding` state itself; a separate set of ids would be a
    // second source of truth.
    if (held.status === "expanding") {
      return held;
    }
    this.#byChildRunId.set(childRunId, { ...held, status: "expanding", refusal: undefined });
    // Opened after the guard: opening a round supersedes, and a dropped press must not abort
    // the expansion already in flight.
    const round = this.#readLineFor(childRunId).openRound();
    const reply = await readChildRunEntries(bridge, childRunId, round.signal, afterCursor);
    // No `catch`: `callDaemon` answers `served` or `refused` for every transport outcome.
    if (!round.isCurrent) {
      this.#restore(childRunId, held);
      return held;
    }
    const settled = this.#settlementOf(held, reply, afterCursor);
    this.#byChildRunId.set(childRunId, settled);
    return settled;
  }

  /** Put back exactly the state a press replaced; a never-expanded row goes back to untracked. */
  #restore(childRunId: RunId, held: ChildRunExpansion): void {
    if (held.status === "summarized") {
      this.#byChildRunId.delete(childRunId);
      return;
    }
    this.#byChildRunId.set(childRunId, held);
  }

  /** What the daemon's answer leaves on screen, over the state the press replaced. */
  #settlementOf(
    held: ChildRunExpansion,
    reply: DaemonReply<TranscriptChildRunExpandResponse>,
    afterCursor: EventCursor | undefined,
  ): ChildRunExpansion {
    if (reply.status === "refused") {
      return {
        ...held,
        status: "expand-failed",
        refusal: reply.refusal,
        retryAfterCursor: afterCursor,
      };
    }
    // Later admissions and removals settle only this page's sends. The next page
    // still starts at the daemon's continuation, before those later events.
    const outcomes = reply.value.hasMore ? reply.value.queueOutcomes : undefined;
    const rows = outcomes ? [...reply.value.entries, ...outcomes] : reply.value.entries;
    return {
      status: "expanded",
      earlierRunIds: reply.value.earlierRunIds,
      afterCursor,
      joinedThrough: reply.value.joinedThrough,
      nextCursor: reply.value.nextCursor,
      entries: rows.map((row) =>
        withEventFileRefs(readTranscriptReadRowAsEvent(row), reply.fileRefs),
      ),
      hasUnreadEntries: reply.value.hasMore,
      refusal: undefined,
    };
  }

  /** This child run's read line, minted on first press; one minted after abandon is born over. */
  #readLineFor(childRunId: RunId): ReadScope {
    const held = this.#readLineByChildRunId.get(childRunId);
    if (held !== undefined) {
      return held;
    }
    const readLine = new ReadScope();
    if (this.#isAbandoned) {
      readLine.abandon();
    }
    this.#readLineByChildRunId.set(childRunId, readLine);
    return readLine;
  }
}

/**
 * Read one child run's entries with the signal that stops the read. The signal is required, so
 * no call reaches `callDaemon` without naming what abandons it.
 */
async function readChildRunEntries(
  bridge: PlatformBridge,
  childRunId: RunId,
  signal: AbortSignal,
  afterCursor?: EventCursor,
): Promise<DaemonReply<TranscriptChildRunExpandResponse>> {
  return callDaemon(
    bridge,
    "transcript.childRun.expand",
    { runId: childRunId, ...(afterCursor === undefined ? {} : { afterCursor }) },
    { signal },
  );
}
