// Review's diff renderer: one virtualized scroller of file headers and rows, the pane's one
// vertical scroller. It owns rows (scroller, window, spacers); the pane owns its chrome. It mounts
// diff text only as text, wraps long lines, and computes intraline segments
// per drawn row from a cache, so virtualization bounds the cost as well as the DOM. The flow draws
// the same rows without a scroller (`InlineDiffBlock.tsx`).

import "./DiffRenderer.css";

import { Fragment, useId, useMemo, useRef, useLayoutEffect } from "react";

import { ErrorBoundary } from "#renderer/components/ErrorBoundary/ErrorBoundary.js";
import { RenderFailureCard } from "#renderer/components/ErrorBoundary/RenderFailureCard.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { useRowWindow } from "#renderer/hooks/useRowWindow.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import {
  DIFF_FILE_ROW_HEIGHT_PX,
  DIFF_ROW_HEIGHT_REM,
  DIFF_VIEWPORT_FALLBACK_HEIGHT_PX,
  DIFF_WINDOW_OVERSCAN_ROWS,
} from "../measures.js";
import type { DiffModel, DiffViewMode } from "../model.js";
import type { ReviewAnnotations, ReviewLine } from "../review.js";
import { useLineNotes } from "../hooks/useLineNotes.js";
import { DiffRowView } from "./DiffRowView.js";
import type { DiffGapExpansion } from "../rows/model.js";
import { DiffRowIndex } from "../rows/flat-index.js";
import { useIntralineSegmentCache } from "../hooks/useIntralineSegmentCache.js";
import { useDiffSyntax } from "../hooks/useDiffSyntax.js";
import { useDiffRowHeightPx } from "../hooks/useDiffRowHeightPx.js";
import { diffFileGutterDigitCount } from "../rows/gutter.js";

/** Props for `DiffRenderer`. */
export interface DiffRendererProps {
  readonly model: DiffModel;
  readonly review?: ReviewAnnotations | undefined;
  readonly folded?: ReadonlySet<string>;
  readonly toggleFile?: (path: string) => void;
  readonly viewMode: DiffViewMode;
  readonly expansion: DiffGapExpansion;
  /**
   * Show only this file of the model, by its wire-verbatim path. A filter, not a smaller
   * model, so `fileIndex` on rows and in `onExpandGap` still addresses `model.files`.
   */
  readonly shownFilePath?: string | undefined;
  readonly onExpandGap: (fileIndex: number, hunkIndex: number) => void;
  /** The scroller's accessible name. Its host knows what this diff is of. */
  readonly label: string;
}

/** The diff as one virtualized scroller of file headers and rows. */
export function DiffRenderer(props: DiffRendererProps): React.JSX.Element {
  const scrollerRef = useRef<HTMLDivElement | null>(null);
  const scrollerScrollbarRef = useDrawOverlayScrollbar(scrollerRef);
  const scrollerId = useId();
  const clock = useBridgeClock();
  const { value: failedFiles, publish: setFailedFiles } = useSubjectScopedState<
    ReadonlySet<number>
  >(props.model, undefined, () => new Set<number>());

  // Re-flattened only when the diff, expansion, shown file or view mode changes, not per scroll.
  // Split view pairs a deletion with its insertion, so the two modes differ in row count.
  const index = useMemo(
    () =>
      new DiffRowIndex(
        props.model,
        props.expansion,
        props.shownFilePath,
        props.viewMode,
        failedFiles,
        props.folded,
      ),
    [props.model, props.expansion, props.shownFilePath, props.viewMode, failedFiles, props.folded],
  );

  const intraline = useIntralineSegmentCache(props.model);
  const syntax = useDiffSyntax(props.model);
  // Each file's line-number columns, read once per model.
  const gutterDigitCounts = useMemo(
    () => props.model.files.map(diffFileGutterDigitCount),
    [props.model],
  );
  const rowHeightPx = useDiffRowHeightPx();

  // Rows are measured, not fixed-height: a wrapped line makes a row taller than the estimate.
  // The window's compensation for a taller row above the fold is its one scroll write past the
  // opening, and both go through the scroll chokepoint.
  const { virtualizer, revealRow } = useRowWindow({
    rowCount: index.rowCount,
    getScrollElement: () => scrollerRef.current,
    clock,
    estimateRowHeightPx: () => rowHeightPx,
    overscanRows: DIFF_WINDOW_OVERSCAN_ROWS,
    initialViewportHeightPx: DIFF_VIEWPORT_FALLBACK_HEIGHT_PX,
  });

  const editor = useLineNotes(props.model, props.review);
  const target = props.review?.target;
  const destination = useMemo(() => target && indexOfLine(index, target), [index, target]);
  const shown = useRef<ReviewLine | undefined>(undefined);
  const position = useRef<{ model: DiffModel; line: ReviewLine | undefined } | undefined>(
    undefined,
  );
  useLayoutEffect(() => {
    if (
      target &&
      destination !== undefined &&
      shown.current !== target &&
      props.shownFilePath === target.path
    ) {
      shown.current = target;
      revealRow(destination);
    } else if (position.current?.line && position.current.model !== props.model) {
      const restored = indexOfLine(index, position.current.line);
      if (restored !== undefined) revealRow(restored, "start");
    }
    return () => {
      const first = virtualizer.range?.startIndex;
      const row = first === undefined || first === 0 ? undefined : index.rowAt(first);
      const file = row && index.model.files[row.fileIndex];
      const line = row && index.lineFor(row);
      const number = line?.headLineNumber ?? line?.baseLineNumber;
      position.current = {
        model: props.model,
        line:
          file && number !== undefined
            ? {
                path: file.path,
                side: line?.headLineNumber === undefined ? "removed" : "added",
                line: number,
              }
            : undefined,
      };
    };
  }, [index, target, destination, props.model, props.shownFilePath, revealRow, virtualizer]);

  if (index.rowCount === 0) {
    return (
      <div className="meridian-diff meridian-diff--empty">
        <Nothing kind="empty" placement="block" title="nothing to review" />
      </div>
    );
  }

  const virtualRows = virtualizer.getVirtualItems();
  // Gather only the rows in view. A single boundary per file protects its neighbors even
  // when the visible window starts partway through that file.
  const files = new Map<number, React.JSX.Element[]>();
  for (const virtualRow of virtualRows) {
    const row = index.rowAt(virtualRow.index);
    if (row === undefined) {
      continue;
    }
    const { fileIndex } = row;
    const rows = files.get(fileIndex) ?? [];
    files.set(fileIndex, rows);
    if (failedFiles.has(fileIndex)) {
      rows.push(
        <div
          key={virtualRow.index}
          role="row"
          aria-rowindex={virtualRow.index + 1}
          data-index={virtualRow.index}
          ref={virtualizer.measureElement}
        >
          <div role="cell">
            <RenderFailureCard regionName="change" onRetry={undefined} />
          </div>
        </div>,
      );
      continue;
    }
    rows.push(
      <DiffRowView
        key={virtualRow.index}
        rowIndex={virtualRow.index}
        row={row}
        index={index}
        intraline={intraline}
        syntax={syntax}
        viewMode={props.viewMode}
        look="review"
        review={props.review}
        editor={editor}
        highlighted={destination === virtualRow.index}
        folded={props.folded?.has(index.model.files[row.fileIndex]?.path ?? "")}
        toggleFile={props.toggleFile}
        onExpandGap={props.onExpandGap}
        gutterDigitCount={gutterDigitCounts[row.fileIndex] ?? 0}
        rowElementRef={virtualizer.measureElement}
      />,
    );
  }

  const className = `meridian-diff meridian-diff--${props.viewMode} meridian-focus-inset`;

  return (
    <div
      className={className}
      ref={scrollerScrollbarRef}
      id={scrollerId}
      // A named tab stop, so the diff can be scrolled and read with a keyboard. A group, not the
      // table, since the bar is drawn inside the scroller and a table holds only its rows; not a
      // region, which would make every diff in a conversation a landmark.
      tabIndex={0}
      role="group"
      aria-label={props.label}
      // The row height has one home, `measures.ts`; the sheet reads it from here so the
      // window arithmetic and the painted rows cannot disagree.
      style={
        {
          "--meridian-diff-file-row-height": `${String(DIFF_FILE_ROW_HEIGHT_PX)}px`,
          "--meridian-diff-row-height": `${String(DIFF_ROW_HEIGHT_REM)}rem`,
        } as React.CSSProperties
      }
    >
      {/* The content box holds the full height so the scrollbar spans the whole diff, and the
          leading spacer puts the window at its offset. Rows stay in flow rather than absolutely
          positioned, so a screen reader can walk them. A table must carry a name, so it takes
          the scroller's rather than a second copy. */}
      <div
        className="meridian-diff__content"
        role="table"
        aria-labelledby={scrollerId}
        aria-rowcount={index.rowCount}
        style={{ blockSize: virtualizer.getTotalSize() }}
      >
        <div
          className="meridian-diff__window"
          style={{ transform: `translateY(${String(virtualRows[0]?.start ?? 0)}px)` }}
        >
          {Array.from(files, ([fileIndex, rows]) =>
            failedFiles.has(fileIndex) ? (
              <Fragment key={fileIndex}>{rows}</Fragment>
            ) : (
              <ErrorBoundary
                key={fileIndex}
                subjectKey={props.model}
                regionName="change"
                clock={clock}
                itemFailure={() => {
                  setFailedFiles((previous) => new Set(previous).add(fileIndex));
                }}
              >
                {rows}
              </ErrorBoundary>
            ),
          )}
        </div>
      </div>
    </div>
  );
}

/** Look up a line only on a jump or a reload, without expanding the diff into a row array. */
function indexOfLine(index: DiffRowIndex, target: ReviewLine): number | undefined {
  const fileIndex = index.model.files.findIndex((file) => file.path === target.path);
  const start = index.rowIndexOfFile(fileIndex);
  if (start === undefined) return undefined;
  for (let cursor = start + 1; cursor < index.rowCount; cursor++) {
    const row = index.rowAt(cursor);
    if (!row || row.fileIndex !== fileIndex) break;
    if (row.kind !== "line") continue;
    const line = index.lineFor(row);
    const number =
      target.side === "added"
        ? (index.pairedLineFor(row) ?? line).headLineNumber
        : line.baseLineNumber;
    if (number === target.line) return cursor;
  }
  return undefined;
}
