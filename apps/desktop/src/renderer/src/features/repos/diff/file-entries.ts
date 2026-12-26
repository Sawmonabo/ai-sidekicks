// The rows of the changed-file list under one filter, as a pure model so the window, the
// keyboard and the selection address one index space. Row zero is the "All files" reset
// control. The filter is a substring match over the wire-verbatim path, not a fuzzy match:
// a subsequence match over a short list of exact paths surfaces paths that merely look wrong.

import { formatCount } from "#renderer/lib/wire/figures.js";
import { diffFileChangeNotes, type DiffModel, type DiffFile } from "./model.js";
import { diffFileCountLabels, type DiffFileCountLabels } from "./rows/row-text.js";

/** Row zero: the control that clears the selected file, and what it counts. */
export interface AllFilesEntry {
  readonly kind: "all-files";
  /** Every file the change set holds, which the filter never narrows. */
  readonly fileCount: number;
}

/** One changed file's row. */
export interface ChangedFileEntry {
  readonly kind: "file";
  readonly ordinal?: number;
  readonly picture?: DiffFile["change"]["kind"];
  /** Wire-verbatim path, rendered as received and never re-rooted. */
  readonly path: string;
  /** Absent for a file with no lines to count, whose zero counts are left off. */
  readonly counts: DiffFileCountLabels | undefined;
  /** What the patch's extended headers said, where they said anything. */
  readonly changeNotes: string;
  /** On a workflow run's comparison, the step that changed the file. */
  readonly stepName?: string;
  readonly turn?: string;
}

/** One row of the changed-file list. Narrow on `kind`. */
export type DiffFileListEntry = AllFilesEntry | ChangedFileEntry;

/** The rows one filter leaves, and how many changed files are among them. */
export interface DiffFileListReading {
  readonly entries: readonly DiffFileListEntry[];
  /**
   * How many changed files matched; zero draws the no-match line. Carried so callers need
   * not subtract row zero from `entries.length`.
   */
  readonly matchCount: number;
}

/**
 * A hidden selection has no row. Row zero means the All files control is selected.
 */
export type SelectedEntryRow =
  /** Row zero for the whole change set, or the row a selected path is drawn on. */
  | { readonly kind: "row"; readonly index: number }
  /** The selected path has no row under this filter. */
  | { readonly kind: "hidden-by-filter" };

/** Read the rows a change set and a filter produce, in the order they are drawn. */
export function diffFileListReading(diff: DiffModel, filterText: string): DiffFileListReading {
  const matching = diff.files.filter(pathFilter(filterText));
  return {
    entries: [
      { kind: "all-files", fileCount: diff.files.length },
      ...matching.map(changedFileEntry),
    ],
    matchCount: matching.length,
  };
}

/** Locate the selected path in the filtered list. */
export function selectedEntryRow(
  entries: readonly DiffFileListEntry[],
  selectedFilePath: string | undefined,
): SelectedEntryRow {
  if (selectedFilePath === undefined) {
    return { kind: "row", index: 0 };
  }
  const found = entries.findIndex(
    (entry) => entry.kind === "file" && entry.path === selectedFilePath,
  );
  return found === -1 ? { kind: "hidden-by-filter" } : { kind: "row", index: found };
}

/** The filter changes the list and leaves the patch selection alone. */
export const HIDDEN_SELECTION_COPY = "This filter hides the selected file.";

/** Compare literal paths using the same substring for resident and paged lists. */
export function pathFilter(text: string): (file: Pick<DiffFile, "path">) => boolean {
  const needle = text.trim().toLowerCase();
  return (file) => !needle || file.path.toLowerCase().includes(needle);
}

/** Format a file only when its row is needed. */
export function changedFileEntry(file: DiffFile): ChangedFileEntry {
  return {
    kind: "file",
    path: file.path,
    counts: diffFileCountLabels(file),
    changeNotes: diffFileChangeNotes(file, "row"),
    ...(file.picture && { picture: file.change.kind }),
    ...(file.newestTurn === undefined ? {} : { turn: `turn ${formatCount(file.newestTurn)}` }),
    ...(file.stepName === undefined ? {} : { stepName: file.stepName }),
  };
}
