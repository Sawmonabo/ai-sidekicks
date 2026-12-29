// The rows of the log whose state still moves: a tool call still running, and an ask still waiting
// on a person. A reply the reveal is still drawing is the reveal engine's to answer, so the feed
// asks it beside this set. The transcript window keeps such a row while it is near the reader;
// past the let-go distance it goes like a settled row and is drawn again, from the store and this
// register, when the reader comes back.

import type { RunState } from "@ai-sidekicks/contracts/run/state";
import { TOOL_CALL_OPENING_EVENT_TYPE } from "@ai-sidekicks/contracts/transcript/row";

import { readQuestion } from "#renderer/store/session/events/question-reading.js";
import { projectedPayload } from "#renderer/store/session/events/wire-payload.js";
import { type WaitingOnPersonRecords } from "#renderer/store/session/waiting-on-person/register.js";
import { readWireString } from "#renderer/lib/wire/strings.js";
import { classifyTranscriptRow } from "../rows/kind.js";
import { rowGrowthOf, sequenceInsertionPosition } from "./row-positions.js";
import { type TranscriptWindowModel } from "./transcript-window.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";

/** The state a live run waits in while its question is open. */
const WAITING_FOR_INPUT: RunState = "waitingForInput";

/**
 * The tool calls and questions of one session's log, kept across its windows, so a window that
 * only grew at its end costs its new rows. Which of them still change is read off the window's
 * live runs and the register of what waits on a person, each time it is asked.
 */
export class ChangingRowIndex {
  #rows: readonly ProjectedTranscriptRow[] = [];
  #isInSequenceOrder = true;
  readonly #toolCallsByRunId = new Map<string, RunToolCalls>();
  /** Each run's newest question, the one its wait on a person answers; earlier ones are settled. */
  readonly #newestQuestionRowIdByRunId = new Map<string, string>();

  /**
   * The ids of the rows still changing, read off the window's rows and the session's register of
   * what waits on a person:
   *
   * - an unanswered opening while its run is live or its background task is pending.
   *   An unnamed call counts only while it is its live run's newest tool row;
   * - the row that opened an approval or intervention the register still holds open;
   * - the newest question asked by a live run whose newest state waits on a person.
   */
  public changingRowIdsOf(
    window: TranscriptWindowModel,
    waitingOnPerson: WaitingOnPersonRecords,
  ): ReadonlySet<string> {
    this.#follow(window.rows);
    const changingRowIds = new Set<string>();
    for (const request of waitingOnPerson.requestsByKey.values()) {
      if (request.openedAtSequence !== undefined && request.closedAtSequence === undefined) {
        for (const rowId of this.#rowIdsAtSequence(request.openedAtSequence)) {
          changingRowIds.add(rowId);
        }
      }
    }
    for (const [runId, questionRowId] of this.#newestQuestionRowIdByRunId) {
      if (
        window.liveRunIds.has(runId) &&
        waitingOnPerson.runsByRunId.get(runId)?.state === WAITING_FOR_INPUT
      ) {
        changingRowIds.add(questionRowId);
      }
    }
    for (const [runId, toolCalls] of this.#toolCallsByRunId) {
      const live = window.liveRunIds.has(runId);
      for (const rowId of toolCalls.runningRowIds) {
        if (live || window.rowsByKey.get(rowId)?.toolHandoff) changingRowIds.add(rowId);
      }
      if (live && toolCalls.unpairedRowId !== undefined) {
        changingRowIds.add(toolCalls.unpairedRowId);
      }
    }
    return changingRowIds;
  }

  // Takes the window's rows up: the new ones when the rows only grew at their end, else all of
  // them again. A newly resolved dispatch can replace a tool card without changing its payload.
  #follow(rows: readonly ProjectedTranscriptRow[]): void {
    const growth = rowGrowthOf(this.#rows, rows);
    const isGrowth =
      growth !== undefined &&
      growth.replacedPositions.every((position) => {
        const previousRow = this.#rows[position] as ProjectedTranscriptRow;
        const nextRow = rows[position] as ProjectedTranscriptRow;
        return (
          previousRow.type === nextRow.type &&
          previousRow.payload === nextRow.payload &&
          classifyTranscriptRow(previousRow)?.kind === classifyTranscriptRow(nextRow)?.kind &&
          !(previousRow.toolResult && !nextRow.toolResult)
        );
      });
    const admitFrom = isGrowth ? growth.appendedFrom : 0;
    if (!isGrowth) {
      this.#isInSequenceOrder = true;
      this.#toolCallsByRunId.clear();
      this.#newestQuestionRowIdByRunId.clear();
    } else {
      // Pairing belongs to the transcript window. A task may settle an older
      // opening after a new one has already taken the same provider call id.
      for (const position of growth.replacedPositions) {
        const opening = rows[position]!;
        if (opening.kind === "run" && opening.toolResult) {
          this.#toolCallsByRunId.get(opening.runId)?.runningRowIds.delete(opening.id);
        }
      }
    }
    for (let position = admitFrom; position < rows.length; position += 1) {
      const row = rows[position] as ProjectedTranscriptRow;
      const previousRow = position === 0 ? undefined : rows[position - 1];
      if (previousRow !== undefined && previousRow.sequence >= row.sequence) {
        this.#isInSequenceOrder = false;
      }
      this.#admit(row);
    }
    this.#rows = rows;
  }

  #admit(row: ProjectedTranscriptRow): void {
    const questionRunId = readQuestion(row)?.runId;
    if (questionRunId !== undefined) {
      this.#newestQuestionRowIdByRunId.set(questionRunId, row.id);
    }
    if (
      row.kind !== "run" ||
      row.type === "agent.toolCall.backgrounded" ||
      (!row.hasToolOpening &&
        !(
          row.hasSessionOpening &&
          (row.type === "agent.toolCall.completed" || row.type === "agent.toolCall.failed")
        ) &&
        classifyTranscriptRow(row)?.kind !== "tool-call")
    ) {
      return;
    }
    let toolCalls = this.#toolCallsByRunId.get(row.runId);
    if (toolCalls === undefined) {
      toolCalls = { runningRowIds: new Set(), unpairedRowId: undefined };
      this.#toolCallsByRunId.set(row.runId, toolCalls);
    }
    // Any newer tool row of the run settles the call that named none.
    toolCalls.unpairedRowId = undefined;
    if (row.type !== TOOL_CALL_OPENING_EVENT_TYPE || row.toolResult) return;
    if (readWireString(projectedPayload(row)["toolCallId"]) === undefined) {
      toolCalls.unpairedRowId = row.id;
    } else {
      toolCalls.runningRowIds.add(row.id);
    }
  }

  #rowIdsAtSequence(sequence: number): readonly string[] {
    if (!this.#isInSequenceOrder) {
      return this.#rows.filter((row) => row.sequence === sequence).map((row) => row.id);
    }
    const rowIds: string[] = [];
    for (
      let position = sequenceInsertionPosition(this.#rows, sequence);
      this.#rows[position]?.sequence === sequence;
      position += 1
    ) {
      rowIds.push((this.#rows[position] as ProjectedTranscriptRow).id);
    }
    return rowIds;
  }
}

/**
 * One run's tool calls still running, by opening row,
 * and its newest tool row when that row named no call.
 */
interface RunToolCalls {
  readonly runningRowIds: Set<string>;
  unpairedRowId: string | undefined;
}
