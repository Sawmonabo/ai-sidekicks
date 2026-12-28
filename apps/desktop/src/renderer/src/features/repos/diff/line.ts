/** The three kinds of line in a unified diff. */
export type DiffLineKind = "context" | "insert" | "delete";

/** The renderer can lay out a diff in one column or two. */
export type DiffViewMode = "unified" | "split";

/** Which version of a file owns a line number or a span of code. */
export type DiffSide = "base" | "head";

/**
 * One run of characters within a line, and whether it is part of what changed. A sequence
 * cannot describe an overlap or out-of-order span, which a string plus range list can.
 */
export interface DiffIntralineSegment {
  readonly text: string;
  /** True where this run is the intraline change, false where it is carried over. */
  readonly changed: boolean;
}

/** One line of one hunk. */
export interface DiffLine {
  readonly kind: DiffLineKind;
  /** Address of a piece whose repeated gutter numbers are suppressed. */
  readonly continuation?: ContextStart & { readonly column: number };
  /** Line number in the base state. Absent on an inserted line. */
  readonly baseLineNumber?: number;
  /** Line number in the head state. Absent on a deleted line. */
  readonly headLineNumber?: number;
  /**
   * The line's text as segments. Producers supply one unchanged segment (the whole line);
   * the word-level split comes from `intraline/segment-cache.ts`. A line with no intraline
   * change is one segment, never an empty list.
   */
  readonly segments: readonly DiffIntralineSegment[];
  /**
   * True where the patch marked this line as the file's last, with no terminator (the
   * `\ No newline at end of file` marker, which sits on the line below in the patch). A
   * fact about the line: a patch that only adds or removes the final newline has identical
   * deleted and inserted text, and nothing else says what changed.
   */
  readonly noNewlineAtEnd?: boolean;
}

/** Corresponding starts of an unchanged run on both sides, numbered from one. */
export interface ContextStart {
  readonly base: number;
  readonly head: number;
}

/**
 * A line with no intraline change: exactly one unchanged segment, as `DiffLine.segments`
 * promises. Every producer of an unsegmented line uses this.
 */
export function wholeLineSegments(text: string): readonly DiffIntralineSegment[] {
  return [{ text, changed: false }];
}

/** One line's text, reassembled from its segments. */
export function diffLineText(line: DiffLine): string {
  let text = "";
  for (const segment of line.segments) {
    text += segment.text;
  }
  return text;
}
