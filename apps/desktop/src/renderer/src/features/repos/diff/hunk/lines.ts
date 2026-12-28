// One hunk's body, read line by line: what each prefix means, where the numbering lands,
// and the `\ No newline at end of file` annotation. `patch-parse.ts` reads the patch's
// structure; this reads inside one hunk.

import { RealClock } from "#renderer/lib/clock.js";
import {
  diagnosticStampAt,
  windowDiagnosticCapture,
} from "#renderer/lib/diagnostic-capture/capture.js";
import type { StructuredPatchHunk } from "diff/lib/types.js";
import type { DiffBlock } from "@ai-sidekicks/contracts/git/local";
import { wholeLineSegments, type DiffLine, type DiffLineKind } from "../line.js";

/** Range counters shared by full patches and streamed Git windows. */
export type HunkRange = Pick<
  StructuredPatchHunk,
  "oldStart" | "newStart" | "oldLines" | "newLines"
>;

/** What each prefix character in a hunk body means. Closed by the format itself. */
const LINE_KIND_BY_PREFIX: Readonly<Record<string, DiffLineKind>> = {
  " ": "context",
  "+": "insert",
  "-": "delete",
};

/** The source a diagnostic record from this module carries. */
const HUNK_LINES_SOURCE = "features/repos/diff/hunk/lines";

/**
 * The prefix the unified format reserves for its one annotation. The prefix is read, not
 * the sentence after it, because producers may localize the text.
 */
const NO_NEWLINE_MARKER_PREFIX = "\\";

/**
 * Map one hunk's prefixed lines onto the model. The two counters advance independently: an
 * insert takes a head number only, a delete a base number only. A `\ No newline at end of
 * file` marker is not a row; it is carried onto the line above, since dropping it would lose
 * a change that only adds or removes the final newline (identical deleted and inserted text).
 */
export function hunkLines(
  prefixedLines: readonly string[],
  oldStart: number,
  newStart: number,
): readonly DiffLine[] {
  const lines: DiffLine[] = [];
  let baseLineNumber = oldStart;
  let headLineNumber = newStart;
  for (const [index, prefixedLine] of prefixedLines.entries()) {
    if (prefixedLine.startsWith(NO_NEWLINE_MARKER_PREFIX)) {
      // Onto the line above; a marker that opens a hunk annotates nothing.
      const annotated = lines.at(-1);
      if (annotated !== undefined) {
        lines[lines.length - 1] = { ...annotated, noNewlineAtEnd: true };
      }
      continue;
    }
    // An empty line is a context line with empty text, the one body line with no prefix:
    // `parsePatch` pushes blank context lines raw (`""`). Dropping it would hide the blank
    // and stop both counters, leaving every later gutter number in the hunk one too low.
    const kind = prefixedLine === "" ? "context" : lineKindOf(prefixedLine);
    // A line without a terminator can end in a literal carriage return. Every other
    // line keeps the file reader's CRLF handling. Copy patch still uses the original text.
    const unterminated = prefixedLines[index + 1]?.startsWith(NO_NEWLINE_MARKER_PREFIX);
    const text = (unterminated ? prefixedLine : withoutTrailingCarriageReturn(prefixedLine)).slice(
      1,
    );
    // Spread rather than `: undefined`: under `exactOptionalPropertyTypes` an optional member
    // set to `undefined` is a different type from an absent one.
    lines.push({
      kind,
      ...(kind === "insert" ? {} : { baseLineNumber }),
      ...(kind === "delete" ? {} : { headLineNumber }),
      segments: wholeLineSegments(text),
    });
    if (kind !== "insert") {
      baseLineNumber += 1;
    }
    if (kind !== "delete") {
      headLineNumber += 1;
    }
  }
  return lines;
}

/** The patch parser splits only at LF, leaving the CR of CRLF on headers and body lines. */
export function withoutTrailingCarriageReturn(line: string): string {
  return line.endsWith("\r") ? line.slice(0, -1) : line;
}

/** The viewport and the whole-file color pass interpret exactly the same signed lines. */
export function decodeBlock(block: DiffBlock, bytes: Uint8Array): readonly DiffLine[] {
  if (block.length !== bytes.byteLength) throw new Error("The patch block is incomplete.");
  const text = new TextDecoder("utf-8", { ignoreBOM: true }).decode(bytes);
  if (block.column !== undefined) {
    const base = block.oldStart,
      head = block.newStart;
    return [
      {
        kind: kindOf(block.oldLines, block.newLines),
        ...(block.column
          ? { continuation: { base, head, column: block.column } }
          : {
              ...(block.oldLines && { baseLineNumber: base }),
              ...(block.newLines && { headLineNumber: head }),
            }),
        segments: wholeLineSegments(text),
        ...(block.unterminated && { noNewlineAtEnd: true }),
      },
    ];
  }
  const raw = text.split("\n");
  if (raw.pop() !== "") throw new Error("The patch block is incomplete.");
  const lines = hunkLines(raw, block.oldStart, block.newStart);
  if (lines.length !== block.lines) throw new Error("The patch line count changed.");
  return lines;
}

/** Side lengths determine which line numbers a block can supply. */
export function kindOf(old: number, head: number): DiffLineKind {
  return !old ? "insert" : !head ? "delete" : "context";
}

/**
 * The line's kind by its prefix. The patch comes from git through the daemon, so a prefix no kind
 * has is outside input: it is recorded and the line drawn as unchanged, which keeps it visible and
 * keeps both counters advancing.
 */
function lineKindOf(prefixedLine: string): DiffLineKind {
  const prefix = prefixedLine.slice(0, 1);
  const kind = LINE_KIND_BY_PREFIX[prefix];
  if (kind !== undefined) {
    return kind;
  }
  windowDiagnosticCapture.record({
    at: diagnosticStampAt(new RealClock()),
    severity: "warning",
    source: HUNK_LINES_SOURCE,
    kind: "unknown-hunk-prefix",
    detail:
      `a hunk body line carried the prefix ${JSON.stringify(prefix)}; ` +
      "drawn as an unchanged line",
  });
  return "context";
}
