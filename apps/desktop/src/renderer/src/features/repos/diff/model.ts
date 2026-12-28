// The typed diff model both the pane and the inline card render, and the closed sets that
// make its illegal states unrepresentable. The word-level split of a line's text is derived
// per rendered row by `intraline/segment-cache.ts`, never at parse time, because computing
// every pair up front costs the whole change set before the virtualizer places a row.

import type {
  DiffFile as WireDiffFile,
  DiffCommit,
  DiffFileUnreadableReason,
  GitDiffFrame,
} from "@ai-sidekicks/contracts/git/local";

import type { FileCatalog } from "./catalog.js";
import type { ReviewCommits } from "#renderer/store/session/composer-requests.js";
import type { HunkBatch } from "./hunk/bands.js";
import type { HunkPages } from "./hunk/pages.js";
import type { FilePathRef } from "#shared/preload-api.js";
import { NO_PREVIEW_LINE } from "#renderer/lib/no-preview.js";

/** The three things a line in a unified diff can be. Closed. */
export const DIFF_LINE_KINDS = ["context", "insert", "delete"] as const;

/** One line kind. Derived from the enumeration. */
export type DiffLineKind = (typeof DIFF_LINE_KINDS)[number];

/** The two ways a diff is laid out. Closed; both are renderer-local state. */
export const DIFF_VIEW_MODES = ["unified", "split"] as const;

/** One view mode. Derived from the enumeration. */
export type DiffViewMode = (typeof DIFF_VIEW_MODES)[number];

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

/** One hunk plus its preceding context, either supplied inline or read from a pinned side. */
export interface DiffHunk {
  /** The patch's original range header, kept for identity and never drawn as code. */
  readonly header: string;
  readonly gap?: ContextStart & { readonly count: number };
  /** The hidden context lines above this hunk, nearest-last. */
  readonly precedingContext: readonly DiffLine[];
  readonly lines: readonly DiffLine[];
  /** Blocks of a comparison too large to hold as individual lines. */
  readonly pages?: HunkPages;
  /** Original hunk address, unchanged when adjacent summaries become readable. */
  readonly ordinal?: number;
  /** A continuation within one hunk has no separator or extra logical ordinal. */
  readonly fragment?: number;
  /** Mounted ancestors retain the readers supplying this interval. */
  readonly parents?: readonly HunkBatch[] | undefined;
  /** Consecutive layout summaries or complete hunks sharing one visible read. */
  readonly batch?: HunkBatch;
}

/**
 * What happened to a file, in the daemon's words: added, deleted, renamed or only modified. A
 * rename carries the path it came from, path-verbatim, so a rename with no old path cannot be
 * written down.
 */
export type DiffFileChange =
  | { readonly kind: Exclude<WireDiffFile["kind"], "renamed"> }
  | { readonly kind: "renamed"; readonly renamedFrom: string };

/**
 * Why a file's patch cannot be drawn: none came, one came in a form this version
 * cannot read (kept as the provider sent it), or the log cannot read its stored text back.
 */
export type DiffPatchUnavailable =
  | { readonly reason: "absent" | "damaged" }
  | { readonly reason: "unreadable"; readonly rawPatch: string };

/**
 * One file's change set. The extended-header members (mode, binary) and the change are why a
 * file can have no hunks; they are carried rather than inferred from `hunks.length === 0`,
 * which cannot say which one it was. Each optional one is absent where nothing declared it.
 */
export interface DiffFile {
  /** Wire-verbatim path, rendered as received and never re-rooted. */
  readonly path: string;
  readonly change: DiffFileChange;
  /** This selection offers a checked picture read, independently of the editor action. */
  readonly picture?: boolean;
  /** A grant is requested only when this header's editor action is pressed. */
  readonly editor?: { read: (signal: AbortSignal) => Promise<FilePathRef | undefined> } | undefined;
  /** Each side's own content identity, absent on sides the source did not pin. */
  readonly oldBlobId?: WireDiffFile["oldBlobId"];
  readonly newBlobId?: WireDiffFile["newBlobId"];
  /** The service authorizes context reads only for these files and this exact comparison. */
  readonly gap?: WireDiffFile["gap"];
  readonly tail?: ContextStart;
  readonly newestTurn?: number | undefined;
  readonly counts?: DiffFileChangeCounts;
  /** True where the file's mode changed, whether or not it has lines to draw. */
  readonly modeChanged?: boolean;
  /** True where the patch states the two sides differ and carries no text for it. */
  readonly binary?: boolean;
  /** Why the daemon could not read the file's contents, where it could not. */
  readonly unreadable?: DiffFileUnreadableReason;
  /** Why this patch cannot be drawn. Review isolates it and the flow keeps its raw text. */
  readonly patchUnavailable?: DiffPatchUnavailable;
  /** On a workflow run's comparison, the name of the step that changed the file. */
  readonly stepName?: string;
  /**
   * The file's own unified patch, wire-verbatim: what a copy of the patch lifts, whole even
   * where only part of it is drawn. Absent where the wire carried none.
   */
  readonly patch?: string;
  readonly hunks: readonly DiffHunk[];
}

/** A whole diff, as the pane and the inline card render it. */
export interface DiffModel {
  /** Proof of the exact comparison a note can be attached to. Never persisted. */
  readonly comparisonTag?: GitDiffFrame["comparisonTag"];
  /** The checkout that supplied this comparison, also required when opening a working file. */
  readonly checkout?: GitDiffFrame["checkout"];
  /** The reviewed tip and address stay with the patch through host updates. */
  readonly headCommitId?: GitDiffFrame["headCommitId"];
  readonly reviewBranch?: GitDiffFrame["reviewBranch"];
  readonly requestUrl?: GitDiffFrame["requestUrl"];
  readonly requestBaseCommitId?: GitDiffFrame["requestBaseCommitId"];
  readonly baseCommitId?: DiffCommit["commitId"] | undefined;
  readonly commits?: ReviewCommits | undefined;
  /** Pinned totals include every file, independently of which rows are resident. */
  readonly totals?: DiffFileChangeCounts;
  readonly baseRef: string;
  readonly headRef: string;
  /** A mounted range of a pinned comparison. Tool patches are already complete. */
  readonly catalog?: FileCatalog;
  readonly firstFile?: number;
  readonly files: readonly DiffFile[];
}

/** Review names the change on the header and list row. The flow uses the empty body instead. */
export type DiffFileNotePlace = "header" | "row" | "flow";

/** How many lines of each kind a file changes, as reported or counted from its hunks. */
export interface DiffFileChangeCounts {
  readonly insertions: number;
  readonly deletions: number;
}

/** Every changed path belongs to the comparison, including paths outside the mounted window. */
export function fileCount(model: DiffModel): number {
  return model.catalog?.count ?? model.files.length;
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

/** Check either side without loading line text to resolve a note or file press. */
export function hasDiffLine(hunk: DiffHunk, side: DiffSide, line: number): boolean {
  if (!hunk.pages && hunk.batch) {
    if (hunk.batch.deferred) return true;
    const { band } = hunk.batch;
    return side === "base"
      ? line >= band.oldStart && line < band.oldEnd
      : line >= band.newStart && line < band.newEnd;
  }
  if (!hunk.pages)
    return hunk.lines.some(
      (item) => (side === "head" ? item.headLineNumber : item.baseLineNumber) === line,
    );
  const range = hunk.pages.range;
  const start = side === "head" ? range.newStart : range.oldStart;
  return line >= start && line < start + (side === "head" ? range.newLines : range.oldLines);
}

/** Count all changed lines once across the files in a comparison or a tool call. */
export function diffChangeCounts(files: readonly DiffFile[]): DiffFileChangeCounts {
  return files.reduce(
    (total, file) => {
      const { insertions, deletions } = diffFileChangeCounts(file);
      total.insertions += insertions;
      total.deletions += deletions;
      return total;
    },
    { insertions: 0, deletions: 0 },
  );
}

/**
 * Count one file's changed lines over the hunks' own lines only: `precedingContext` is
 * context, so counting it would make totals depend on how much of the gaps a reader expanded.
 */
export function diffFileChangeCounts(file: DiffFile): DiffFileChangeCounts {
  if (file.counts) return file.counts;
  let insertions = 0;
  let deletions = 0;
  for (const hunk of file.hunks) {
    for (const line of hunk.lines) {
      if (line.kind === "insert") {
        insertions += 1;
      } else if (line.kind === "delete") {
        deletions += 1;
      }
    }
  }
  return { insertions, deletions };
}

/**
 * Review marks binary files even when folded. The flow writes the reason for any missing
 * preview alongside the change in the body. The displayed line is also read aloud and copied.
 */
export function diffFileChangeNotes(file: DiffFile, place: DiffFileNotePlace): string {
  const notes: string[] = [];
  const { change } = file;
  if (change.kind === "renamed") {
    notes.push(place === "row" ? "renamed" : `renamed from ${change.renamedFrom}`);
  } else if (change.kind !== "modified") {
    notes.push(change.kind);
  }
  if (file.modeChanged === true) {
    notes.push("mode changed");
  }
  if (file.picture) notes.push("picture");
  else if (file.binary || place === "flow") {
    const reason = diffFileUnshownReason(file);
    if (reason !== undefined) notes.push(reason);
  }
  return notes.join(" · ");
}

/**
 * Why a file's contents are not drawn, in the console's own words, written where its lines would
 * be: binary contents, the cause the daemon could not read them, or why a tool call's patch
 * cannot be drawn; absent for a file whose lines can be drawn.
 */
export function diffFileUnshownReason(file: DiffFile): string | undefined {
  if (file.picture && !file.hunks.length) return "View picture";
  if (file.binary === true) {
    return NO_PREVIEW_LINE;
  }
  if (file.unreadable !== undefined) {
    return unreadableFileReason(file.unreadable);
  }
  return file.patchUnavailable === undefined
    ? undefined
    : PATCH_UNAVAILABLE_COPY[file.patchUnavailable.reason];
}

/**
 * The text a file's `Copy patch` lifts: its patch, or a patch this version cannot read as the
 * provider sent it; absent where there is nothing to copy.
 */
export function diffFileCopiedPatch(file: DiffFile): string | undefined {
  return file.patchUnavailable?.reason === "unreadable"
    ? file.patchUnavailable.rawPatch
    : file.patch;
}

/** The same refusal in a change set and a whole-file view. */
export function unreadableFileReason(reason: DiffFileUnreadableReason): string {
  return UNREADABLE_REASON_COPY[reason];
}

const UNREADABLE_REASON_COPY: Readonly<Record<DiffFileUnreadableReason, string>> = {
  permissionDenied: "Permission denied",
  notRegularFile: "Not a regular file",
};

/** What a file whose tool-call patch cannot be drawn says, one line per reason. */
const PATCH_UNAVAILABLE_COPY: Readonly<Record<DiffPatchUnavailable["reason"], string>> = {
  absent: "no patch was sent for this file",
  unreadable: "this version cannot read this change — shown as sent",
  damaged: "this change's stored text is damaged",
};
