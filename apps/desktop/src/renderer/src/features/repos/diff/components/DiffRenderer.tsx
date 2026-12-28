// Review's diff renderer: one virtualized scroller of file headers and rows, the pane's one
// vertical scroller. It owns rows (scroller, window, spacers); the pane owns its chrome. It mounts
// diff text only as text, wraps long lines, and computes intraline segments
// per drawn row from a cache, so virtualization bounds the cost as well as the DOM. The flow draws
// the same rows without a scroller (`InlineDiffBlock.tsx`).

import "./DiffRenderer.css";

import { Fragment, useId, useLayoutEffect, useMemo, useRef } from "react";

import { ErrorBoundary } from "#renderer/components/ErrorBoundary/ErrorBoundary.js";
import { RenderFailureCard } from "#renderer/components/ErrorBoundary/RenderFailureCard.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { isEditableTarget } from "#renderer/lib/editable-target.js";
import { useLocalKeybinding } from "#renderer/registries/keybindings/hooks/useLocalKeybinding.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { DIFF_FILE_ROW_HEIGHT_PX, DIFF_ROW_HEIGHT_REM } from "../measures.js";
import type { FileNavigation } from "../hooks/useCatalogWindow.js";
import { fileCount, type DiffModel, type DiffFileChange } from "../model.js";
import type { DiffViewMode } from "../line.js";
import type { ReviewAnnotations } from "../review.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { ReviewSource, ReviewVisit } from "../history.js";
import type { ReviewJump } from "../hooks/useDiffModelViewState.js";
import { useHunkWindows } from "../hooks/useHunkWindows.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useDiffPosition } from "../hooks/useDiffPosition.js";
import { useDiffGaps } from "../hooks/useDiffGaps.js";
import { pageKey } from "../gap-pages.js";
import type { useLineNotes } from "../hooks/useLineNotes.js";
import { DiffRowView } from "./DiffRowView.js";
import { DiffMeasurements, DiffRowIndex } from "../rows/flat-index.js";
import { useIntralineSegmentCache } from "../hooks/useIntralineSegmentCache.js";
import { useDiffSyntax } from "../hooks/useDiffSyntax.js";

/** Props for `DiffRenderer`. */
export interface DiffRendererProps {
  readonly model: DiffModel;
  readonly openPicture?:
    | ((path: string, ordinal: number, change: DiffFileChange["kind"]) => void)
    | undefined;
  readonly navigation?: FileNavigation | undefined;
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
  readonly reload?: (() => void) | undefined;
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
  >(props.model, undefined, () => {
    const failed = new Set<number>();
    props.model.files.forEach((file, index) => {
      if (file.patchUnavailable?.reason === "unreadable") failed.add(index);
    });
    return failed;
  });

  const windows = useHunkWindows(props.model, props.folded);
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
        windows.shown,
        expansion,
        props.viewMode,
        failedFiles,
        props.folded,
        pages ? totals : undefined,
        measurements,
        props.model,
      ),
    [
      windows.shown,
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
  const syntax = useDiffSyntax(props.model, pages?.syntax);
  const {
    destination,
    moving,
    headerHeight,
    measureRow,
    landing,
    within,
    onContextReady,
    virtualizer,
    screen,
    windowStart,
    jumpToEnd,
    prepareFold,
  } = useDiffPosition(index, scrollerRef, props.visit, props.jump, expand, props.navigation);
  function revealFocusedControl(event: React.FocusEvent<HTMLDivElement>): void {
    const header = event.currentTarget.previousElementSibling;
    const scroller = scrollerRef.current;
    if (!header || !scroller) return;
    // The browser may consider a gutter control hidden behind a sticky header visible.
    const covered =
      scroller.getBoundingClientRect().top +
      header.getBoundingClientRect().height -
      event.target.getBoundingClientRect().top;
    if (covered > 0) virtualizer.scrollToOffset(scroller.scrollTop - covered);
  }
  const nextFile = useLocalKeybinding("review.nextFile");
  const previousFile = useLocalKeybinding("review.previousFile");
  function moveFile(event: React.KeyboardEvent<HTMLDivElement>): void {
    if (event.defaultPrevented || event.repeat || isEditableTarget(event.target)) return;
    if (
      props.navigation &&
      !event.altKey &&
      !event.shiftKey &&
      (event.key === "Home" || event.key === "End")
    ) {
      event.preventDefault();
      props.navigation.edge(event.key === "End");
    } else jumpToEnd(event);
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
    const ordinal = (props.model.firstFile ?? 0) + file + (forward ? 1 : -1);
    const neighbor = props.model.files[file + (forward ? 1 : -1)];
    if (neighbor) {
      event.currentTarget.focus({ preventScroll: true });
      props.selectFile(neighbor.path);
    } else if (props.navigation && ordinal >= 0 && ordinal < fileCount(props.model)) {
      event.currentTarget.focus({ preventScroll: true });
      props.navigation.neighbor(ordinal);
    }
    event.preventDefault();
  }

  const virtualRows = virtualizer.getVirtualItems();
  useLayoutEffect(() => {
    const first = virtualRows[0];
    const last = virtualRows.at(-1);
    if (!props.navigation || !first || !last || moving()) return;
    if (Math.abs((scrollerRef.current?.scrollTop ?? 0) - (virtualizer.scrollOffset ?? 0)) > 1)
      return;
    const top = index.rowAt(windowStart + first.index);
    const bottom = index.rowAt(windowStart + last.index);
    if (top && bottom) props.navigation.viewport(top.fileIndex, bottom.fileIndex);
  });
  if (index.rowCount === 0) {
    return (
      <div className="meridian-diff meridian-diff--empty">
        <Nothing
          kind="empty"
          placement="block"
          title={`No changes against ${props.model.baseRef}`}
        />
      </div>
    );
  }

  // Leave room to place a selected header at the top, or a line just below it.
  // Extra room beyond that would let End hide the final line under the header.
  const start = landing === undefined ? 0 : (virtualizer.measurementsCache[landing]?.start ?? 0);
  const blockSize = props.jump?.end
    ? virtualizer.getTotalSize()
    : Math.max(
        virtualizer.getTotalSize(),
        start -
          headerHeight +
          Math.min(
            within,
            landing === undefined ? 0 : (virtualizer.measurementsCache[landing]?.size ?? 0),
          ) +
          (virtualizer.scrollRect?.height ?? 0),
      );
  // A contiguous window can omit only its first file's header. Keep the same keyed
  // row even when it precedes the entire measured band, without mounting the gap.
  const first = virtualRows[0];
  const firstRow = first && index.rowAt(windowStart + first.index);
  const continuation = firstRow && firstRow.kind !== "file-header" ? firstRow.fileIndex : undefined;
  const header = continuation === undefined ? undefined : index.rowIndexOfFile(continuation);
  const { toggleFile } = props;
  const files = new Map<number, React.JSX.Element[]>();
  const announced = new Set<string>();
  const rowsInView =
    header === undefined
      ? virtualRows
      : [{ index: header - windowStart, key: index.measurementKey(header) }, ...virtualRows];
  for (const virtualRow of rowsInView) {
    const rowIndex = windowStart + virtualRow.index;
    const row = index.rowAt(rowIndex);
    if (row === undefined) {
      continue;
    }
    const { fileIndex } = row;
    const measure = measureRow(rowIndex);
    const rows = files.get(fileIndex) ?? [];
    files.set(fileIndex, rows);
    if (failedFiles.has(fileIndex)) {
      rows.push(
        <div
          key={virtualRow.key}
          role="row"
          aria-rowindex={rowIndex + 1}
          data-index={virtualRow.index}
          ref={measure}
        >
          <div role="cell">
            <RenderFailureCard regionName="change" onRetry={undefined} />
          </div>
        </div>,
      );
      continue;
    }
    const file = index.model.files[fileIndex];
    const directory = file?.hunks[0]?.batch;
    if (directory?.deferred && file && !props.folded?.has(file.path))
      windows.visible.add(directory);
    const hunk = "hunkIndex" in row ? file?.hunks[row.hunkIndex] : undefined;
    const batch = hunk?.batch;
    for (const parent of hunk?.parents ?? []) windows.visible.add(parent);
    if (batch) windows.visible.add(batch);
    if (batch && row.kind === "line") {
      const key = JSON.stringify([fileIndex, batch.band.start]);
      const announce =
        virtualRow.index >= (virtualizer.range?.startIndex ?? 0) && !announced.has(key);
      if (announce) announced.add(key);
      rows.push(
        <div
          key={virtualRow.key}
          role="row"
          aria-rowindex={rowIndex + 1}
          data-index={virtualRow.index}
          ref={measure}
          className="meridian-diff__row meridian-diff__row--gap"
        >
          <span role="cell">
            {announce &&
              (windows.held.get(batch) === false ? (
                <>
                  {"Couldn't load lines "}
                  <TryAgainButton
                    onPress={() =>
                      batch.source.lost.aborted && props.reload
                        ? props.reload()
                        : windows.retry(batch)
                    }
                  />
                </>
              ) : (
                <LoadingNotice clock={clock} placement="inline" title="Loading lines…" />
              ))}
          </span>
        </div>,
      );
      continue;
    }
    const original = index.source.files[fileIndex];
    const page =
      row.kind === "context" && original
        ? pageKey({ ...row, file: original, checkout: props.model.checkout })
        : row.kind === "line" && file?.hunks[row.hunkIndex]?.pages
          ? JSON.stringify([
              fileIndex,
              row.hunkIndex,
              file.hunks[row.hunkIndex]?.pages?.notice(row.lineIndex, row.piece ?? 0),
            ])
          : undefined;
    const announceGap =
      !page || (virtualRow.index >= (virtualizer.range?.startIndex ?? 0) && !announced.has(page));
    if (page && announceGap) announced.add(page);
    const visible =
      virtualRow.index >= (virtualizer.range?.startIndex ?? 0) &&
      virtualRow.index <= (virtualizer.range?.endIndex ?? -1);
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
        openPicture={
          props.openPicture && file?.picture && row.kind === "unshown-reason"
            ? () =>
                props.openPicture?.(
                  file.path,
                  (props.model.firstFile ?? 0) + fileIndex,
                  file.change.kind,
                )
            : undefined
        }
        editor={props.editor}
        visible={visible}
        onDraftVisible={visible ? props.onDraftVisible : undefined}
        highlighted={destination === rowIndex}
        folded={props.folded?.has(index.model.files[row.fileIndex]?.path ?? "")}
        toggleFile={
          toggleFile && row.kind === "file-header"
            ? (path) => {
                prepareFold(fileIndex);
                toggleFile(path);
              }
            : undefined
        }
        reload={props.reload}
        onExpandGap={(gap, direction, step) => {
          scrollerRef.current?.focus({ preventScroll: true });
          expand(gap, direction, step);
        }}
        screen={screen}
        pages={pages}
        announceGap={announceGap}
        onContextReady={onContextReady}
        gutterDigitCount={index.gutter(row.fileIndex)}
        {...(measure && { rowElementRef: measure })}
      />,
    );
  }

  const className = `meridian-diff meridian-diff--${props.viewMode} meridian-focus-inset`;
  const windowOffset = {
    className: "meridian-diff__window",
    style: { paddingBlockStart: first?.start ?? 0 },
  };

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
      {/* Use a real leading spacer so sticky positions resolve against the scroller.
          Each file's row group ends at the next header, which pushes this one away. */}
      <div
        className="meridian-diff__content"
        role="table"
        aria-labelledby={scrollerId}
        aria-rowcount={
          index.exact && fileCount(props.model) === props.model.files.length ? index.rowCount : -1
        }
        style={{ blockSize }}
      >
        <div {...(continuation === undefined && windowOffset)}>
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
                <div
                  role="rowgroup"
                  className="meridian-diff__file"
                  data-continuation={fileIndex === continuation || undefined}
                >
                  {rows[0]}
                  <div
                    {...(fileIndex === continuation && windowOffset)}
                    onFocus={revealFocusedControl}
                  >
                    {rows.slice(1)}
                  </div>
                </div>
              </ErrorBoundary>
            ),
          )}
        </div>
      </div>
    </div>
  );
}
