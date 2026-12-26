// Review's diff renderer: one virtualized scroller of file headers and rows, the pane's one
// vertical scroller. It owns rows (scroller, window, spacers); the pane owns its chrome. It mounts
// diff text only as text, wraps long lines, and computes intraline segments
// per drawn row from a cache, so virtualization bounds the cost as well as the DOM. The flow draws
// the same rows without a scroller (`InlineDiffBlock.tsx`).

import "./DiffRenderer.css";

import { Fragment, useId, useMemo, useRef } from "react";

import { ErrorBoundary } from "#renderer/components/ErrorBoundary/ErrorBoundary.js";
import { RenderFailureCard } from "#renderer/components/ErrorBoundary/RenderFailureCard.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { isEditableTarget } from "#renderer/lib/editable-target.js";
import { useLocalKeybinding } from "#renderer/registries/keybindings/hooks/useLocalKeybinding.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { DIFF_FILE_ROW_HEIGHT_PX, DIFF_ROW_HEIGHT_REM } from "../measures.js";
import type { DiffModel, DiffViewMode } from "../model.js";
import type { ReviewAnnotations } from "../review.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { ReviewSource, ReviewVisit } from "../history.js";
import type { ReviewJump } from "../hooks/useDiffModelViewState.js";
import { useDiffPosition } from "../hooks/useDiffPosition.js";
import { useDiffGaps } from "../hooks/useDiffGaps.js";
import { pageKey } from "../gap-pages.js";
import type { useLineNotes } from "../hooks/useLineNotes.js";
import { DiffRowView } from "./DiffRowView.js";
import { DiffMeasurements, DiffRowIndex } from "../rows/flat-index.js";
import { useIntralineSegmentCache } from "../hooks/useIntralineSegmentCache.js";
import { useDiffSyntax } from "../hooks/useDiffSyntax.js";
import { diffFileGutterDigitCount, diffGutterDigitCount } from "../rows/gutter.js";

/** Props for `DiffRenderer`. */
export interface DiffRendererProps {
  readonly model: DiffModel;
  readonly review?: ReviewAnnotations | undefined;
  readonly editor?: ReturnType<typeof useLineNotes>;
  readonly onDraftVisible?: (visible: boolean) => void;
  readonly folded?: ReadonlySet<string>;
  readonly toggleFile?: (path: string) => void;
  readonly viewMode: DiffViewMode;
  readonly bridge?: PlatformBridge;
  readonly source?: ReviewSource | undefined;
  readonly visit?: ReviewVisit;
  readonly jump?: ReviewJump | undefined;
  readonly selectFile?: (path: string) => void;
  /** The scroller's accessible name. Its host knows what this diff is of. */
  readonly reload?: (() => void) | undefined;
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

  const { expansion, expand, totals, pages } = useDiffGaps(
    props.model,
    props.visit,
    props.source,
    props.bridge,
  );
  // Changes to the visible window never rebuild the comparison.
  // Split view pairs a deletion with its insertion, so the two modes differ in row count.
  const measurements = useMemo(() => new DiffMeasurements(), []);
  const index = useMemo(
    () =>
      new DiffRowIndex(
        props.model,
        expansion,
        props.viewMode,
        failedFiles,
        props.folded,
        pages ? totals : undefined,
        measurements,
      ),
    [
      props.model,
      expansion,
      totals,
      measurements,
      pages,
      props.viewMode,
      failedFiles,
      props.folded,
    ],
  );

  const intraline = useIntralineSegmentCache(props.model);
  const syntax = useDiffSyntax(props.model);
  // Each file's line-number columns, read once per model.
  const gutterDigitCounts = useMemo(
    () =>
      props.model.files.map((file) =>
        props.folded?.has(file.path) ? 0 : diffFileGutterDigitCount(file),
      ),
    [props.model, props.folded],
  );
  const {
    destination,
    landing,
    within,
    onContextReady,
    virtualizer,
    screen,
    windowStart,
    jumpToEnd,
  } = useDiffPosition(index, scrollerRef, props.visit, props.jump, expand);
  const nextFile = useLocalKeybinding("review.nextFile");
  const previousFile = useLocalKeybinding("review.previousFile");
  function moveFile(event: React.KeyboardEvent<HTMLDivElement>): void {
    if (event.defaultPrevented || event.repeat || isEditableTarget(event.target)) return;
    jumpToEnd(event);
    if (event.defaultPrevented) {
      event.currentTarget.focus({ preventScroll: true });
      return;
    }
    if (!props.selectFile) return;
    const forward = nextFile(event.nativeEvent);
    if (!forward && !previousFile(event.nativeEvent)) return;
    const first = virtualizer.getVirtualItemForOffset(event.currentTarget.scrollTop);
    const focused =
      event.target instanceof Element
        ? event.target.closest("[role=row][data-index]")?.getAttribute("data-index")
        : undefined;
    const source = focused ? Number(focused) : first?.index;
    const file = source === undefined ? undefined : index.rowAt(windowStart + source)?.fileIndex;
    if (file === undefined) return;
    const neighbor = props.model.files[file + (forward ? 1 : -1)];
    if (neighbor) {
      event.currentTarget.focus({ preventScroll: true });
      props.selectFile(neighbor.path);
    }
    event.preventDefault();
  }

  if (index.rowCount === 0) {
    return (
      <div className="meridian-diff meridian-diff--empty">
        <Nothing kind="empty" placement="block" title="nothing to review" />
      </div>
    );
  }

  const virtualRows = virtualizer.getVirtualItems();
  // Give even the last file room to reach the top when explicitly selected.
  const start = landing === undefined ? 0 : (virtualizer.measurementsCache[landing]?.start ?? 0);
  const blockSize = Math.max(
    virtualizer.getTotalSize(),
    start +
      Math.min(
        within,
        landing === undefined ? 0 : (virtualizer.measurementsCache[landing]?.size ?? 0),
      ) +
      (virtualizer.scrollRect?.height ?? 0),
  );
  // Gather only the rows in view. A single boundary per file protects its neighbors even
  // when the visible window starts partway through that file.
  const files = new Map<number, React.JSX.Element[]>();
  const announced = new Set<string>();
  for (const virtualRow of virtualRows) {
    const rowIndex = windowStart + virtualRow.index;
    const row = index.rowAt(rowIndex);
    if (row === undefined) {
      continue;
    }
    const { fileIndex } = row;
    const rows = files.get(fileIndex) ?? [];
    files.set(fileIndex, rows);
    if (failedFiles.has(fileIndex)) {
      rows.push(
        <div
          key={virtualRow.key}
          role="row"
          aria-rowindex={rowIndex + 1}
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
    const file = props.model.files[fileIndex];
    const page =
      row.kind === "context" && file
        ? pageKey({ ...row, file, checkout: props.model.checkout })
        : undefined;
    const announceGap =
      !page || (virtualRow.index >= (virtualizer.range?.startIndex ?? 0) && !announced.has(page));
    if (page && announceGap) announced.add(page);
    const total = file?.gap && totals.get(file.gap)?.total;
    const widest =
      total === undefined || !file?.tail ? 0 : total + Math.max(0, file.tail.base - file.tail.head);
    rows.push(
      <DiffRowView
        key={virtualRow.key}
        rowIndex={rowIndex}
        windowStart={windowStart}
        row={row}
        index={index}
        intraline={intraline}
        syntax={syntax}
        viewMode={props.viewMode}
        look="review"
        review={props.review}
        editor={props.editor}
        onDraftVisible={
          virtualRow.index >= (virtualizer.range?.startIndex ?? 0) &&
          virtualRow.index <= (virtualizer.range?.endIndex ?? -1)
            ? props.onDraftVisible
            : undefined
        }
        highlighted={destination === rowIndex}
        folded={props.folded?.has(index.model.files[row.fileIndex]?.path ?? "")}
        toggleFile={props.toggleFile}
        reload={props.reload}
        onExpandGap={(gap, direction, step) => {
          scrollerRef.current?.focus({ preventScroll: true });
          expand(gap, direction, step);
        }}
        screen={screen}
        pages={pages}
        announceGap={announceGap}
        onContextReady={onContextReady}
        gutterDigitCount={Math.max(
          gutterDigitCounts[row.fileIndex] ?? 0,
          diffGutterDigitCount(widest),
        )}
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
      onKeyDown={moveFile}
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
        style={{ blockSize }}
      >
        <div
          className="meridian-diff__window"
          style={{ transform: `translateY(${String(virtualRows[0]?.start ?? 0)}px)` }}
        >
          {Array.from(files, ([fileIndex, rows]) =>
            failedFiles.has(fileIndex) ? (
              <Fragment key={props.model.files[fileIndex]?.path ?? fileIndex}>{rows}</Fragment>
            ) : (
              <ErrorBoundary
                key={props.model.files[fileIndex]?.path ?? fileIndex}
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
