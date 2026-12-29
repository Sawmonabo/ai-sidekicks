// A whole row's text, read from the source the row is drawn from rather than from its drawing, so
// a selection copies the rows the window let go between its ends. Each kind gives what its card
// draws: a message its body, a tool its word, input and result, a system message its time and
// line with any last lines a process printed and its summary while open, a group header its line.
//   - A reply's body is its live lane, else what it drew while the log held it, else the body the
//     log stores for it; an open tool row's output is its live lane, else its stored body.
//   - A body the log holds as its size alone is copied whole, as a copy reads it in full before it
//     reads its row, whether or not its control was pressed; never the control's words.
//   - Where the log holds no body for a row, the copy carries the words the row draws in its place
//     when it comes back, so a row is never dropped from a copy without saying so: an unread body
//     its badge, a turn recorded without content its sentence. A reasoning row copies all the
//     reasoning recorded, even when its newest three lines alone are drawn.

import type { SelectedPatches } from "../rows/off-list-patches.js";
import type { PatchProjection } from "#renderer/registries/inline-cards/registry.js";
import { joinIntoPieces, type PiecedText } from "#renderer/lib/text/pieces.js";
import { formatClockTime } from "#renderer/lib/wire/figures.js";
import { readWireString } from "#renderer/lib/wire/strings.js";
import { projectedPayload } from "#renderer/store/session/events/wire-payload.js";
import { argumentBody, compactSubject, toolArguments } from "../rows/tool-arguments.js";
import { type RowRevealContextValue } from "../reveal/components/RowRevealProvider.js";
import { publishedTextOf, type PublishedText } from "#renderer/lib/text/published.js";
import { withoutResidualEscapesInPieces } from "../rows/ansi/escape-sequences.js";
import { UNREAD_BODY_TITLE } from "../rows/bodies/MachineBody.js";
import { UNAVAILABLE_BODY_TITLE } from "../rows/bodies/UnavailableBody.js";
import { classifyTranscriptRow, isFoldableCall } from "../rows/kind.js";
import { type TranscriptRowDensity } from "../rows/renderer.js";
import {
  sessionTaskAnswerStart,
  sessionToolLines,
  sessionToolReading,
  sessionToolOpen,
} from "../rows/session-tool.js";
import {
  isShortToolOutput,
  allowsToolOutput,
  toolResultLine,
  toolRowHeadingOf,
  toolRowHeadingText,
} from "../rows/tool-heading.js";
import type { PlanProposedPayload } from "@ai-sidekicks/contracts/plan";
import { questionText } from "#renderer/store/session/events/question-reading.js";
import { userMessageTextOf } from "../rows/user-message.js";
import { childStateWords, runGroupHeadingOf, runGroupHeadingText } from "../runs/heading.js";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import {
  childActivityWords,
  childFailureWords,
  childUsageWords,
} from "#renderer/lib/child-run-words.js";
import { effortWord } from "#renderer/lib/provider-binding/effort.js";
import { systemMessageLinesOf } from "../system-messages/classifier.js";
import { type TranscriptWindowModel } from "../window/transcript-window.js";
import { type CopyFlavor } from "#renderer/components/Markdown/drawn-text.js";
import { type SelectedPart } from "./conversation-selection.js";
import { replyCopyFlavorOf, type DrawnRowText } from "./drawn-reply-text.js";
import {
  type ProjectedFullBody,
  type ProjectedRowContent,
  type ProjectedTranscriptRow,
} from "#renderer/store/session/entities/vocabulary.js";

/** Where a row's body is read from: the log's window, the live lanes, and how the list draws it. */
export interface RowBodySources {
  readonly transcriptWindow: TranscriptWindowModel;
  readonly reveal: RowRevealContextValue;
  /** A row's fold as the list hands it over, which says whether an open call's output is drawn. */
  readonly densityOf: (rowId: string) => TranscriptRowDensity;
}

/** What a row's text is read from: where its body is, its large body read in full, its clock. */
export interface RowTextSources extends RowBodySources {
  /** Only dispatch anchors in the copied window can name a child here. */
  readonly childrenByRunId?: ReadonlyMap<string, ChildRunLink>;
  readonly foldedRunGroupKeys?: ReadonlySet<string>;
  /** The directory used to disambiguate same-named peers. */
  readonly directory?: Parameters<typeof sessionToolReading>[1];
  /**
   * A large body a copy read in full, by its row's id, or `undefined` where none was read, as in
   * a composition that reads no bodies; the row then copies its unread badge.
   */
  readonly fullBodyOf: (rowId: string) => ProjectedFullBody | undefined;
  /** Project tools only, and only while a selection needs the full row. */
  readonly patches?: SelectedPatches | undefined;
  /** The locale a row's time is written in. */
  readonly clockLocale: string;
  /** The system messages whose summary is open, which copy it under their line. */
  readonly openedSummaryRowIds: ReadonlySet<string>;
  /** A visible patch has a separate disclosure for the invocation that made it. */
  readonly openedOutputRowIds?: ReadonlySet<string>;
  /** The window a long output is stripped of its escape sequences in, a slice at a time. */
  readonly view: Window;
}

/**
 * A whole row's text and the flavor it copies as, or `undefined` for a key the log no longer
 * holds or a row that draws no text: at once, or once a tool row's long output is stripped of its
 * escape sequences in slices.
 */
export function readRowText(
  rowKey: string,
  sources: RowTextSources,
): SelectedPart | Promise<SelectedPart> | undefined {
  const toolRow = toolRowAt(rowKey, sources);
  return toolRow === undefined
    ? readRowTextAtOnce(rowKey, sources)
    : readToolRowText(toolRow, sources);
}

/**
 * The text of a row's body alone, as `readRowText` reads it: an open call's output without the
 * lines above it, at once or once a long one is stripped of its escape sequences in slices,
 * nothing for a folded call, and any other row's whole text, which is its body.
 */
export function readRowBodyText(
  rowKey: string,
  sources: RowTextSources,
): string | Promise<string> | undefined {
  const toolRow = toolRowAt(rowKey, sources);
  if (toolRow === undefined) {
    return readRowTextAtOnce(rowKey, sources)?.text;
  }
  const body = rowBodyOf(toolRow, sources);
  if (body === undefined) {
    return undefined;
  }
  const start = sessionTaskAnswerStart(toolRow);
  if (start !== undefined) {
    const content = loggedContentOf(toolRow, sources);
    return content?.status === "available" ? content.body.slice(start) : undefined;
  }
  const output = withoutResidualEscapesInPieces(toolOutputOf(body, toolRow, sources), sources.view);
  return output instanceof Promise ? output.then((stripped) => stripped.text) : output.text;
}

/**
 * The id of the row at `rowKey` when its text reads a body the log holds as its size alone: a
 * reply with no drawing or lane, an open call with no lane. A copy reads it in full before it
 * reads the row; a folded call copies no output, so it reads none.
 */
export function readLargeBodyRowId(rowKey: string, sources: RowBodySources): string | undefined {
  const row = sources.transcriptWindow.rowsByKey.get(rowKey);
  return row !== undefined &&
    !sources.transcriptWindow.systemMessageByRowId.has(row.id) &&
    rowBodyOf(row, sources)?.from === "log" &&
    row.content?.status === "large"
    ? (row.toolResult?.id ?? row.id)
    : undefined;
}

/**
 * The text a reply row draws, and the flavor it copies as: its live lane while one runs, else
 * what it drew while the log held it, else `undefined`.
 */
export function replyRowTextOf(
  rowId: string,
  reveal: RowRevealContextValue,
): DrawnRowText | undefined {
  const recorded = reveal.drawnReplyText.drawnTextOf(rowId);
  const live = reveal.publishedTextFor(rowId);
  if (live !== undefined) {
    return { text: live, flavor: recorded?.flavor ?? replyCopyFlavorOf(live) };
  }
  return recorded;
}

/** The row at `rowKey` when it is a tool row rather than a system message, else `undefined`. */
function toolRowAt(rowKey: string, sources: RowTextSources): ProjectedTranscriptRow | undefined {
  const row = sources.transcriptWindow.rowsByKey.get(rowKey);
  return row !== undefined &&
    !sources.transcriptWindow.systemMessageByRowId.has(row.id) &&
    classifyTranscriptRow(row)?.kind === "tool-call"
    ? row
    : undefined;
}

/** The whole text of a row that is not a tool row, as `readRowText` reads it. */
function readRowTextAtOnce(rowKey: string, sources: RowTextSources): SelectedPart | undefined {
  const { transcriptWindow } = sources;
  const runGroup = transcriptWindow.runGroupByHeaderKey.get(rowKey);
  if (runGroup !== undefined) {
    return { flavor: "text", text: runGroupHeadingText(runGroupHeadingOf(runGroup)) };
  }
  const dispatch = sources.childrenByRunId && transcriptWindow.dispatches.get(rowKey);
  if (dispatch) {
    if (sources.foldedRunGroupKeys?.has(rowKey)) return plainPart([`Sidekick ${dispatch.length}`]);
    return plainPart(
      dispatch.flatMap((id) => {
        const child = sources.childrenByRunId?.get(id);
        if (!child) return [];
        const { head, state } = child;
        const effort = head.effort === undefined ? undefined : effortWord(head.effort);
        const status =
          state === "failed" ? childFailureWords(head, sources.clockLocale) : head.result;
        return [
          [head.agentName ?? "Sidekick", head.task, head.modelId, effort, childStateWords(state)]
            .filter(Boolean)
            .join(" · "),
          childActivityWords(head.activity, state),
          status,
          childUsageWords(head, sources.clockLocale),
        ].filter((line): line is string => !!line);
      }),
    );
  }
  const row = transcriptWindow.rowsByKey.get(rowKey);
  if (row === undefined) {
    return undefined;
  }
  const systemMessage = transcriptWindow.systemMessageByRowId.get(row.id);
  if (systemMessage !== undefined) {
    const [label, ...details] = systemMessageLinesOf(
      systemMessage,
      sources.openedSummaryRowIds.has(row.id),
    );
    const time = formatClockTime(systemMessage.timestamp, sources.clockLocale, "minute");
    return plainPart([[label, time].join(" "), ...details]);
  }
  switch (classifyTranscriptRow(row)?.kind) {
    case "plan": {
      const { text } = projectedPayload(row) as unknown as PlanProposedPayload;
      return { flavor: "markdown", text };
    }
    case "question":
      return { flavor: "text", text: questionText(row) };
    case "user-message": {
      const message = userMessageTextOf(row);
      return message === undefined ? undefined : { flavor: "text", text: message };
    }
    case "agent-message": {
      const body = rowBodyOf(row, sources);
      if (body?.from === "drawing") {
        return { flavor: body.flavor, ...joinIntoPieces(body.text.chunks()) };
      }
      const content = loggedContentOf(row, sources);
      const stored = storedBodyOf(content);
      return stored === undefined
        ? { flavor: "text", text: unreadBodyTextOf(content) }
        : {
            flavor: replyCopyFlavorOf(stored, readWireString(projectedPayload(row)["contentType"])),
            ...joinIntoPieces(stored.chunks()),
          };
    }
    case "thinking": {
      const text =
        storedBodyOf(loggedContentOf(row, sources)) ?? sources.reveal.publishedTextFor(row.id);
      return text === undefined ? undefined : { flavor: "text", ...joinIntoPieces(text.chunks()) };
    }
    default:
      // A row of no kind draws no text; a tool row is read by `readToolRowText`.
      return undefined;
  }
}

/**
 * The tool line and its result, with a long output stripped of its escape sequences in slices.
 */
function readToolRowText(
  row: ProjectedTranscriptRow,
  sources: RowTextSources,
): SelectedPart | Promise<SelectedPart> {
  if (row.sessionTool !== undefined) {
    const content = loggedContentOf(row, sources);
    const reading = sessionToolReading(
      content === undefined ? row : { ...row, content },
      sources.directory,
      sources.clockLocale,
    );
    const { word, subject, failed, files } = reading;
    const { elapsed } = toolRowHeadingOf(row);
    const open = sessionToolOpen(row, sources.densityOf(row.id) === "collapsed");
    return plainPart([
      [word, subject, failed ? "Failed" : undefined, elapsed].filter(Boolean).join(" "),
      ...sessionToolLines(reading, open),
      ...(open ? files : []),
    ]);
  }
  const reading = toolRowHeadingOf(row);
  if (reading.patchCall && sources.patches && sources.densityOf(row.id) === "expanded") {
    // The copy lends a large body only for this call. Keep it through the layout read.
    const loaded =
      reading.outputId && row.content?.status === "large"
        ? sources.fullBodyOf(reading.outputId)
        : undefined;
    const result = loaded ? { ...row, content: loaded } : row;
    return sources.patches
      .measure({
        location: reading.patchCall,
        heading: reading,
        inRun: sources.transcriptWindow.runGroupKeyByRowId.has(row.id),
      })
      .then((patch) => readToolResult(result, sources, reading, patch));
  }
  return readToolResult(row, sources, reading);
}

function readToolResult(
  row: ProjectedTranscriptRow,
  sources: RowTextSources,
  reading: ReturnType<typeof toolRowHeadingOf>,
  patch?: PatchProjection,
): SelectedPart | Promise<SelectedPart> {
  const counts =
    patch?.counts ??
    (reading.patchCall && sources.densityOf(row.id) === "collapsed"
      ? sources.patches?.foldedCounts.get(reading.patchCall.rowId)
      : undefined);
  const input = toolArguments(row, reading.argument);
  const compact = sources.densityOf(row.id) === "collapsed";
  // Whole reads copy as individual calls, without the group that disambiguates their links.
  // Keep each path and location intact even when the call's output is folded.
  const line = toolRowHeadingText(
    reading,
    counts,
    compact && !reading.isFileRead ? compactSubject(reading, input) : reading.argument,
  );
  const body = rowBodyOf(row, sources);
  const live = allowsToolOutput(row) ? sources.reveal.publishedTextFor(row.id) : undefined;
  const stored = reading.outputId === undefined ? undefined : storedBodyOf(row.content);
  const summary =
    body === undefined || reading.failed || reading.outcome !== undefined
      ? toolResultLine(reading, live ?? stored)
      : "";
  const result = [reading.exit, summary].filter(Boolean).join(" ");
  const argumentsText =
    compact || (patch && !sources.openedOutputRowIds?.has(row.id))
      ? ""
      : argumentBody(input, reading.argument);
  const partOf = (output?: PiecedText): SelectedPart => ({
    flavor: "text",
    ...(patch ? { preformatted: true } : {}),
    ...joinIntoPieces([
      line,
      ...(argumentsText ? ["\n", argumentsText] : []),
      ...(patch?.changes.text.length ? ["\n", ...patch.changes.pieces] : []),
      ...(result ? ["\n", result] : []),
      ...(output ? ["\n", ...output.pieces] : []),
    ]),
  });
  if (
    body === undefined ||
    (reading.failed && !reading.outcome && !live && stored && isShortToolOutput(stored))
  ) {
    return partOf();
  }
  const output = withoutResidualEscapesInPieces(toolOutputOf(body, row, sources), sources.view);
  return output instanceof Promise ? output.then(partOf) : partOf(output);
}

/** Lines of plain text, each on a line of its own, as a row's blocks are read. */
function plainPart(lines: readonly string[]): SelectedPart {
  return { flavor: "text", text: lines.join("\n") };
}

/**
 * Where a reply's body or an open call's output is read from for its text: what it draws, from a
 * live lane or as a reply last drew it, else the log.
 */
type RowBody =
  | { readonly from: "drawing"; readonly text: PublishedText; readonly flavor: CopyFlavor }
  | { readonly from: "log" };

/** Where `row`'s body is read from, or `undefined` for a folded call or a row with no body. */
function rowBodyOf(row: ProjectedTranscriptRow, sources: RowBodySources): RowBody | undefined {
  switch (classifyTranscriptRow(row)?.kind) {
    case "thinking":
      return { from: "log" };
    case "agent-message": {
      const drawn = replyRowTextOf(row.id, sources.reveal);
      return drawn === undefined
        ? { from: "log" }
        : { from: "drawing", text: drawn.text, flavor: drawn.flavor };
    }
    case "tool-call": {
      if (row.sessionTool) {
        return sessionTaskAnswerStart(row) !== undefined &&
          sessionToolOpen(row, sources.densityOf(row.id) === "collapsed")
          ? { from: "log" }
          : undefined;
      }
      if (!allowsToolOutput(row)) return undefined;
      const liveText = sources.reveal.publishedTextFor(row.id);
      if (!liveText && toolRowHeadingOf(row).outputId === undefined) return undefined;
      const isOpen =
        isFoldableCall(row, liveText !== undefined) && sources.densityOf(row.id) === "expanded";
      return !isOpen
        ? undefined
        : liveText === undefined
          ? { from: "log" }
          : { from: "drawing", text: liveText, flavor: "text" };
    }
    default:
      return undefined;
  }
}

/** A row's body as the log holds it, one holder, a large one as the copy read it in full. */
function loggedContentOf(
  row: ProjectedTranscriptRow,
  sources: RowTextSources,
): ProjectedRowContent | undefined {
  return row.content?.status === "large"
    ? (sources.fullBodyOf(row.toolResult?.id ?? row.id) ?? row.content)
    : row.content;
}

/** An open tool row's output, else the words drawn in its place. */
function toolOutputOf(
  body: RowBody,
  row: ProjectedTranscriptRow,
  sources: RowTextSources,
): PublishedText {
  const content = body.from === "log" ? loggedContentOf(row, sources) : undefined;
  const output = body.from === "drawing" ? body.text : storedBodyOf(content);
  return output ?? publishedTextOf(unreadBodyTextOf(content));
}

/** The body the log stores, where it holds one. */
function storedBodyOf(content: ProjectedRowContent | undefined): PublishedText | undefined {
  return content?.status === "available" ? content.body : undefined;
}

/** The words a row with no body to copy draws in its place. */
function unreadBodyTextOf(content: ProjectedRowContent | undefined): string {
  return content?.status === "unavailable" ? UNAVAILABLE_BODY_TITLE : UNREAD_BODY_TITLE;
}
