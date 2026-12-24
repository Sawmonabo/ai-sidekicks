import { useMemo } from "react";

import { DerivedFigure } from "#renderer/components/DerivedFigure/DerivedFigure.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { type WindowedRowTargetProps } from "#renderer/components/WindowedListRow/WindowedListRow.js";
import { type DiffFileListEntry } from "../file-entries.js";
import { DiffStepMark } from "./DiffStepMark.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";

/** What one file-list row's control is drawn from, plus the row's target props. */
export type DiffFileEntryButtonProps = {
  readonly entry: DiffFileListEntry;
  readonly isSelected: boolean;
  readonly onSelectFilePath: (path: string | undefined) => void;
} & WindowedRowTargetProps;

/**
 * One row's control: the reset at row zero, or one changed file. The list has one tab stop, so
 * the roving `tabIndex` and target marker (`lib/windowed-row-markers.ts`) arrive together from
 * the row's renderer form and go onto this button alone. Marking the `<li>` while the stop sat
 * on the button left `focus()` a no-op in Chromium, so the ring never moved.
 */
export function DiffFileEntryButton({
  entry,
  isSelected,
  onSelectFilePath,
  ...targetProps
}: DiffFileEntryButtonProps): React.JSX.Element {
  const selectedPath = entry.kind === "all-files" ? undefined : entry.path;
  const entryFace = useMemo(() => renderEntryFace(entry), [entry]);
  // The path is the button's hover label, so the keyboard on the button shows a truncated path
  // whole, as the pointer anywhere on it does.
  return (
    <HoverLabel text={selectedPath} textRole="visible-text">
      <button
        type="button"
        className="meridian-diff-files__entry meridian-focus-inset"
        aria-current={isSelected}
        {...targetProps}
        onClick={() => {
          onSelectFilePath(selectedPath);
        }}
      >
        {entryFace}
      </button>
    </HoverLabel>
  );
}

/** A row's words and figures: the reset's file count, or one file's path, notes and counts. */
function renderEntryFace(entry: DiffFileListEntry): React.JSX.Element {
  const split = entry.kind === "file" ? entry.path.lastIndexOf("/") + 1 : 0;
  return entry.kind === "all-files" ? (
    <>
      <span className="meridian-diff-files__path">All files</span>
      <DerivedFigure text={formatCount(entry.fileCount)} />
    </>
  ) : (
    <>
      <span className="meridian-diff-files__path" data-hover-label-overflow="">
        <bdi className="meridian-diff-files__folder" data-hover-label-overflow="">
          {entry.path.slice(0, split)}
        </bdi>
        <bdi>{entry.path.slice(split)}</bdi>
      </span>
      {entry.newestTurn === undefined ? null : <span>turn {formatCount(entry.newestTurn)}</span>}
      {entry.stepName === undefined ? null : <DiffStepMark stepName={entry.stepName} />}
      {entry.changeNotes.length === 0 ? null : (
        <HoverLabel text={entry.changeNotes.join(", ")} textRole="visible-text">
          <span className="meridian-diff-files__change">{entry.changeNotes.join(", ")}</span>
        </HoverLabel>
      )}
      {entry.counts === undefined ? null : (
        <span className="meridian-diff-files__counts">
          <DerivedFigure text={`+${formatCount(entry.counts.insertions)}`} />
          <DerivedFigure text={`−${formatCount(entry.counts.deletions)}`} />
        </span>
      )}
    </>
  );
}
