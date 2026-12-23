// The child runs this window's log names, summarized: the row projection's half of the seam
// `dispatches/child-run-entries.ts` reads. A run whose `agent.run.queued` creation row names a
// parent is a child run, said by the daemon; the summary is stamped on that one row per
// child, the only row naming both.

import type { ChildRunSummary } from "@ai-sidekicks/contracts/transcript/child-run-summary";
import type { RunFailureCause } from "@ai-sidekicks/contracts/run/failure-cause";
import type { RunId } from "@ai-sidekicks/contracts/run/id";
import { RUN_INITIAL_STATE, type RunState } from "@ai-sidekicks/contracts/run/state";
import { transcriptRunIdOf } from "@ai-sidekicks/contracts/transcript/run-attribution";
import {
  RUN_QUEUED_EVENT_KIND,
  runStateForTransitionKind,
} from "#renderer/store/session/events/run/state-kinds.js";
import { readWireString } from "#renderer/lib/wire/strings.js";
import {
  payloadOf,
  type ProjectedSessionEvent,
} from "#renderer/store/session/entities/vocabulary.js";

/**
 * The child runs a log names, folded one event at a time, so an appended event costs only the
 * child it names. Each summary keeps its object until its child moves, so a row carrying it keeps
 * its identity while nothing about the child changed.
 */
export class ChildRunSummaries {
  readonly #readingsByRunId = new Map<string, ChildRunReading>();
  /** Each child's summary as last composed, by the creation event it is stamped on. */
  readonly #summaryByEventId = new Map<string, ChildRunSummary>();

  /**
   * Fold one event in, in log order. Answers the creation event id whose summary the event moved,
   * or `undefined` when it moved none.
   *
   * `state` is read from the newest lifecycle beat's kind, `failureCause` from its
   * `agent.run.failed` where that is the newest, `eventCount` counts the log's events attributed
   * to the child, and `completeness` is `complete` because the log keeps every event a child
   * wrote and no child-run detail fetch happens here.
   */
  public admit(event: ProjectedSessionEvent): string | undefined {
    const runId = event.childRunSummary?.runId ?? transcriptRunIdOf(event.payload);
    if (runId === undefined) {
      return undefined;
    }
    if (event.kind === RUN_QUEUED_EVENT_KIND) {
      admitChildRun(this.#readingsByRunId, event, runId);
    }
    const reading = this.#readingsByRunId.get(runId);
    if (reading === undefined) {
      // Not a child run, or an event that arrived before its creation event: nothing to summarize.
      return undefined;
    }
    if (runId === reading.parentRunId) return undefined;
    // A page can begin partway through a run and several fragments can make one visible row.
    // Preserve the daemon's count and any incompleteness it observed beyond the held window.
    if (event.childRunSummary !== undefined) {
      const previous = this.#summaryByEventId.get(reading.creationEventId);
      if (previous !== undefined && previous.eventCount > event.childRunSummary.eventCount) {
        return undefined;
      }
      reading.hasSummary = true;
      this.#summaryByEventId.set(reading.creationEventId, event.childRunSummary);
      return reading.creationEventId;
    }
    if (reading.hasSummary) return undefined;
    reading.eventCount += 1;
    const announcedState = runStateForTransitionKind(event.kind);
    if (announcedState !== undefined) {
      reading.state = announcedState;
      reading.failureCause = payloadOf(event, "agent.run.failed")?.failureCause ?? null;
    }
    this.#summaryByEventId.set(reading.creationEventId, {
      runId: runId as RunId,
      parentRunId: reading.parentRunId as RunId,
      state: reading.state,
      failureCause: reading.failureCause,
      eventCount: reading.eventCount,
      completeness: { state: "complete" },
    });
    return reading.creationEventId;
  }

  /** The summary stamped on one creation event, or `undefined` for an event carrying none. */
  public summaryOf(eventId: string): ChildRunSummary | undefined {
    return this.#summaryByEventId.get(eventId);
  }
}

/** What the fold has learned about one child run, before it is composed. */
interface ChildRunReading {
  /** The row the summary is stamped on — this child's own creation row. */
  readonly creationEventId: string;
  readonly parentRunId: string;
  state: RunState;
  failureCause: RunFailureCause | null;
  eventCount: number;
  hasSummary: boolean;
}

/**
 * Records a creation row that names a parent, or leaves the run unrecorded.
 *
 * A row naming no parent, or one whose parent is not a string, produces no reading.
 */
function admitChildRun(
  readingsByRunId: Map<string, ChildRunReading>,
  event: ProjectedSessionEvent,
  runId: string,
): void {
  const payload = event.payload;
  const parentRunId = readWireString(payload?.["parentRunId"]);
  if (parentRunId === undefined || readingsByRunId.has(runId)) {
    return;
  }
  readingsByRunId.set(runId, {
    creationEventId: event.id,
    parentRunId,
    state: RUN_INITIAL_STATE,
    failureCause: null,
    eventCount: 0,
    hasSummary: false,
  });
}
