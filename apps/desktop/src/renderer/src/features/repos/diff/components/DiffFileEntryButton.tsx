import { useMemo } from "react";

import { DerivedFigure } from "#renderer/components/DerivedFigure/DerivedFigure.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { type WindowedRowTargetProps } from "#renderer/components/WindowedListRow/WindowedListRow.js";
import { type ChangedFileEntry, type DiffFileListEntry } from "../file-entries.js";
import { FilePathLabel } from "./FilePathLabel.js";
import { DiffStepMark } from "./DiffStepMark.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";

/** What one file-list row's control is drawn from, plus the row's target props. */
export type DiffFileEntryButtonProps = {
  readonly entry: DiffFileListEntry | undefined;
  readonly grouped: boolean;
  readonly failed: boolean;
  readonly isSelected: boolean;
  readonly onSelectFilePath: (
    path: string | undefined,
    ordinal?: number,
    picture?: ChangedFileEntry["picture"],
  ) => void;
} & WindowedRowTargetProps;

/**
 * One row's control: the reset at row zero, or one changed file. The list has one tab stop, so
 * the roving `tabIndex` and target marker (`lib/windowed-row-markers.ts`) arrive together from
 * the row's renderer form and go onto this button alone. Marking the `<li>` while the stop sat
 * on the button left `focus()` a no-op in Chromium, so the ring never moved.
 */
export function DiffFileEntryButton({
  entry,
  grouped,
  failed,
  isSelected,
  onSelectFilePath,
  ...targetProps
}: DiffFileEntryButtonProps): React.JSX.Element {
  const selectedPath = entry?.kind === "file" ? entry.path : undefined;
  const entryFace = useMemo(
    () => (entry ? renderEntryFace(entry, grouped) : undefined),
    [entry, grouped],
  );
  // The path is the button's hover label, so the keyboard on the button shows a truncated path
  // whole, as the pointer anywhere on it does.
  return (
    <HoverLabel text={selectedPath} textRole="visible-text">
      <button
        type="button"
        className="meridian-diff-files__entry meridian-focus-inset"
        aria-current={isSelected}
        aria-haspopup={entry?.kind === "file" && entry.picture ? "dialog" : undefined}
        aria-disabled={!entry}
        aria-busy={!entry && !failed}
        aria-label={entry ? undefined : failed ? "File unavailable" : "Loading file"}
        {...targetProps}
        onClick={() => {
          if (entry)
            onSelectFilePath(
              selectedPath,
              entry.kind === "file" ? entry.ordinal : undefined,
              entry.kind === "file" ? entry.picture : undefined,
            );
        }}
      >
        {entryFace}
      </button>
    </HoverLabel>
  );
}

/** A row's words and figures: the reset's file count, or one file's path, notes and counts. */
function renderEntryFace(entry: DiffFileListEntry, grouped: boolean): React.JSX.Element {
  return entry.kind === "all-files" ? (
    <>
      <span className="meridian-diff-files__all">All files</span>
      <DerivedFigure text={formatCount(entry.fileCount)} />
    </>
  ) : (
    <>
      <FilePathLabel path={entry.path} nameOnly={grouped} rowHasLabel />
      {entry.turn === undefined ? null : <span>{entry.turn}</span>}
      {entry.stepName === undefined ? null : <DiffStepMark stepName={entry.stepName} />}
      {entry.changeNotes.length === 0 ? null : (
        <HoverLabel text={entry.changeNotes} textRole="visible-text">
          <span className="meridian-diff-files__change">{entry.changeNotes}</span>
        </HoverLabel>
      )}
      {entry.counts === undefined ? null : (
        <span className="meridian-diff-files__counts">
          <DerivedFigure text={entry.counts.insertions} />
          <DerivedFigure text={entry.counts.deletions} />
        </span>
      )}
    </>
  );
}
