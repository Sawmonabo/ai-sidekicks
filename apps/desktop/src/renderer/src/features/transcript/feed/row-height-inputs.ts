// What the row measurement table estimates an unmeasured row of the feed's list by: the height
// kind it draws as and the length of its body. Read for the list the feed holds, for a page of
// history the feed has not drawn yet, and for the calls a long run's window is cut in.

import { CONTENT_LENGTH_PAYLOAD_KEY } from "@ai-sidekicks/contracts/event/declared-variants";

import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import { projectedPayload, readWireCount } from "#renderer/store/session/events/wire-payload.js";
import { readRunWindowEdgeKey, type RunWindowMeasure } from "../runs/call-window.js";
import { type RowHeightKind } from "../rows/height-kind.js";
import { classifyTranscriptRow, isFoldableCall } from "../rows/kind.js";
import { type TranscriptViewportBinding } from "../viewport/hooks/useTranscriptViewport.js";
import { type TranscriptWindowModel } from "../window/transcript-window.js";
import { sessionToolOpen } from "../rows/session-tool.js";
import { toolRowHeadingOf } from "../rows/tool-heading.js";
import { briefSummaryKey, hasSummary } from "../system-messages/content.js";
import { densityFor } from "./fold-state.js";

/** How the feed draws a row of its list, beyond the row itself. */
export interface RowDrawing {
  /** The calls the reader folded; every other call with a body draws open. */
  readonly foldedCallRowIds: ReadonlySet<string>;
  /** The calls whose output the reader opened whole; every other open call's output draws cut. */
  readonly openedOutputRowIds: ReadonlySet<string>;
  /** The system messages whose summary the reader opened; every other one draws closed. */
  readonly openedSummaryRowIds: ReadonlySet<string>;
  /** Whether a row's output is still streaming in. */
  readonly isRevealing: (rowId: string) => boolean;
}

/** What a row's height is estimated from: the viewport's table, and how the feed draws the row. */
export interface RowHeightEstimates extends RowDrawing {
  readonly estimatedRowHeightPx: TranscriptViewportBinding["estimatedRowHeightPx"];
}

/** The estimates a long run's window is cut in, with the screen it is measured against. */
export interface RunWindowEstimates extends RowHeightEstimates {
  /** The viewport's height in pixels. */
  readonly screenHeightPx: () => number;
}

/**
 * How the feed's latest render draws its list: the window and folds the viewport reads a row's
 * height kind and body length through. The latest render's rather than the last commit's, since
 * the viewport's pass runs in the render that brings its rows and lays them out there.
 */
export class RenderedRowDrawing implements RowDrawing {
  /** The height kind a key of the list draws as; stable for the instance. */
  public readonly heightKindOf = (rowKey: string): RowHeightKind =>
    rowHeightKindOf(this.#transcriptWindow, this, rowKey);

  /** The body length a key of the list draws; stable for the instance. */
  public readonly bodyLengthOf = (rowKey: string): number | undefined =>
    rowBodyLengthOf(this.#transcriptWindow, this.#drawing.isRevealing, rowKey);

  /** Stable reader for the unmeasured rows of the viewport's current window. */
  public readonly settledRowOf = (rowKey: string): ProjectedTranscriptRow | undefined =>
    settledRowOf(this.#transcriptWindow, this.#drawing.isRevealing, rowKey);

  #transcriptWindow: TranscriptWindowModel;
  #drawing: RowDrawing;

  public constructor(transcriptWindow: TranscriptWindowModel, drawing: RowDrawing) {
    this.#transcriptWindow = transcriptWindow;
    this.#drawing = drawing;
  }

  public get foldedCallRowIds(): ReadonlySet<string> {
    return this.#drawing.foldedCallRowIds;
  }

  public get openedOutputRowIds(): ReadonlySet<string> {
    return this.#drawing.openedOutputRowIds;
  }

  public get openedSummaryRowIds(): ReadonlySet<string> {
    return this.#drawing.openedSummaryRowIds;
  }

  /** Takes the window and folds a render draws, before the viewport's pass in it reads them. */
  public adopt(transcriptWindow: TranscriptWindowModel, drawing: RowDrawing): void {
    this.#transcriptWindow = transcriptWindow;
    this.#drawing = drawing;
  }

  public isRevealing(rowId: string): boolean {
    return this.#drawing.isRevealing(rowId);
  }
}

/**
 * The height kind the feed draws a key of its list as, decided as the row dispatch and the tool
 * card decide what to draw: a call draws its body only where it has one and nobody folded it, and
 * the body's output whole once the reader opened it. A row `isRevealing` names has a body before
 * it has a count.
 */
export function rowHeightKindOf(
  transcriptWindow: TranscriptWindowModel,
  drawing: RowDrawing,
  rowKey: string,
): RowHeightKind {
  if (transcriptWindow.reads?.byKey.has(rowKey)) return "tool-call-collapsed";
  if (transcriptWindow.disclosures?.labelByKey.has(rowKey) === true) {
    return "system-message";
  }
  if (transcriptWindow.runGroupByHeaderKey.has(rowKey)) {
    return "run-group-header";
  }
  if (readRunWindowEdgeKey(rowKey, transcriptWindow.runGroupByHeaderKey) !== undefined) {
    return "run-window-edge";
  }
  const row = transcriptWindow.rowsByKey.get(rowKey);
  if (row === undefined) {
    return "not-loaded";
  }
  const systemMessage = transcriptWindow.systemMessageByRowId.get(row.id);
  if (systemMessage !== undefined) {
    // The last lines a dead process printed, or a summary the reader opened, draw under the line,
    // so the row starts taller.
    if (
      (hasSummary(systemMessage) && drawing.openedSummaryRowIds.has(row.id)) ||
      (systemMessage.briefBy !== undefined &&
        drawing.openedSummaryRowIds.has(briefSummaryKey(row.id)))
    ) {
      return "system-message-summary-opened";
    }
    if (systemMessage.briefBy !== undefined || systemMessage.conversion?.note !== undefined)
      return "system-message-detail";
    if (systemMessage.lastLines !== undefined) {
      return "system-message-last-lines";
    }
    return systemMessage.detail === undefined ? "system-message" : "system-message-detail";
  }
  const kind = classifyTranscriptRow(row)?.kind;
  if (kind === undefined) {
    // A card the kind table does not name, which the registered renderer draws: one line until
    // it measures, as a tool row is.
    return "tool-call-collapsed";
  }
  if (kind === "question" || kind === "plan") return "agent-message";
  if (kind !== "tool-call") {
    return kind;
  }
  const folded = densityFor(row.id, drawing.foldedCallRowIds) === "collapsed";
  if (row.sessionTool !== undefined) {
    if (!sessionToolOpen(row, folded)) return "tool-call-collapsed";
  } else {
    const revealing = drawing.isRevealing(row.id);
    if (folded || !isFoldableCall(row, revealing)) {
      // A waiting line occupies the same space as a result. Estimate it before
      // cutting a run window, including on history pages outside the mounted list.
      const live =
        row.toolHandoff !== undefined ||
        (row.kind === "run" && transcriptWindow.liveRunIds.has(row.runId));
      const heading = toolRowHeadingOf(row, live);
      const output =
        heading.outputId !== undefined &&
        (row.content?.status === "large" ||
          (row.content?.status === "available" && row.content.body.length > 0));
      return revealing ||
        output ||
        heading.failed ||
        heading.outcome !== undefined ||
        heading.startedAt !== undefined
        ? "tool-call-summary"
        : "tool-call-collapsed";
    }
  }
  return drawing.openedOutputRowIds.has(row.id) ? "tool-call-output-opened" : "tool-call-expanded";
}

/**
 * The UTF-8 byte length of the body a key of the feed's list draws, or `undefined` for a row that
 * reports none. A row `isRevealing` names reports none: it pairs its whole body's length with
 * the height of the part drawn so far.
 */
export function rowBodyLengthOf(
  transcriptWindow: TranscriptWindowModel,
  isRevealing: (rowId: string) => boolean,
  rowKey: string,
): number | undefined {
  const row = settledRowOf(transcriptWindow, isRevealing, rowKey);
  if (row === undefined) {
    return undefined;
  }
  return readWireCount(projectedPayload(row), CONTENT_LENGTH_PAYLOAD_KEY);
}

/** The height, in pixels, the viewport's table estimates a key of `transcriptWindow` at. */
export function estimatedRowHeightPxOf(
  transcriptWindow: TranscriptWindowModel,
  estimates: RowHeightEstimates,
  rowKey: string,
): number {
  return estimates.estimatedRowHeightPx(
    rowKey,
    rowHeightKindOf(transcriptWindow, estimates, rowKey),
    rowBodyLengthOf(transcriptWindow, estimates.isRevealing, rowKey),
    settledRowOf(transcriptWindow, estimates.isRevealing, rowKey),
  );
}

/** The measure a long run's window over `transcriptWindow`'s rows is cut in. */
export function runWindowMeasureOf(
  transcriptWindow: TranscriptWindowModel,
  estimates: RunWindowEstimates,
): RunWindowMeasure {
  return {
    screenHeightPx: estimates.screenHeightPx,
    rowHeightPx: (rowId) => estimatedRowHeightPxOf(transcriptWindow, estimates, rowId),
  };
}

function settledRowOf(
  transcriptWindow: TranscriptWindowModel,
  isRevealing: (rowId: string) => boolean,
  rowKey: string,
): ProjectedTranscriptRow | undefined {
  const row = transcriptWindow.rowsByKey.get(rowKey);
  return row === undefined || isRevealing(row.id) ? undefined : row;
}
