// One change set on screen: the toolbar, the changed-file list and the rows. Split from
// `DiffPane.tsx` so the view-state hooks do not run for addresses that hold no diff.

import "./DiffChangeSet.css";

import { useCallback, useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import { comparisonKey, type ReviewSource, type ReviewView } from "../history.js";
import { useDiffRowHeightPx } from "../hooks/useDiffRowHeightPx.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { type ReviewAnnotations, matchesNoteAnchor } from "../review.js";

import { DIFF_VIEWPORT_FALLBACK_HEIGHT_PX } from "../measures.js";
import { PaneEdge, type PaneEdgeLimits } from "#renderer/components/PaneEdge/PaneEdge.js";
import { usePaneControls } from "#renderer/components/PaneFrame/usePaneControls.js";
import { useRootFontSizePx } from "#renderer/hooks/useRootFontSizePx.js";
import { observeElementResize } from "#renderer/lib/element-resize.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { ErrorBoundary } from "#renderer/components/ErrorBoundary/ErrorBoundary.js";
import { paneRegionName } from "#renderer/components/PaneFrame/PaneFrame.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { DiffFileList } from "./DiffFileList.js";
import { ProjectFile } from "./StoredFile/ProjectFile.js";
import { DiffRenderer } from "./DiffRenderer.js";
import { DiffToolbar } from "./DiffToolbar.js";
import { ReviewDraft } from "./ReviewDraft.js";
import { useDiffViewControls } from "../hooks/useDiffViewControls.js";
import { useHunkLines } from "../hooks/useHunkWindows.js";
import { fileCount, type DiffFileChange, type DiffModel } from "../model.js";
import { useDiffModelViewState } from "../hooks/useDiffModelViewState.js";
import { useLineNotes } from "../hooks/useLineNotes.js";

/** What one change set is drawn from. */
export interface DiffChangeSetProps {
  readonly diff: DiffModel;
  readonly paused?: boolean;
  readonly source?: ReviewSource;
  readonly reload?: (() => void) | undefined;
  readonly view: ReviewView;
  readonly foldSlot?: HTMLSpanElement | null | undefined;
  readonly empty?: string;
  readonly review?: ReviewAnnotations | undefined;
}

/** The toolbar, changed-file list and rows of one diff, with the view state that diff owns. */
export function DiffChangeSet(props: DiffChangeSetProps): React.JSX.Element {
  const initial = props.diff;
  const probe = useRef<HTMLDivElement>(null);
  const rootSize = useRootFontSizePx();
  const [openingRows, setOpeningRows] = useState<number>();
  const rowHeight = useDiffRowHeightPx();
  const viewControls = useDiffViewControls(props.view.store);
  const modelViewState = useDiffModelViewState(
    initial,
    props.review,
    props.view.history,
    comparisonKey(initial, props.source),
    openingRows,
    viewControls.viewMode,
    probe,
    rootSize,
    !!props.paused,
  );
  const {
    diff,
    selectedFilePath,
    selectFilePath,
    review: annotations,
    defaultWidth,
    allFolded,
    navigation,
    failure,
  } = modelViewState;
  const review = useMemo(() => {
    if (!annotations || !annotations.notes.length) return annotations;
    const files = new Map(diff.files.map((file) => [file.path, file]));
    return {
      ...annotations,
      notes: annotations.notes.filter((note) =>
        matchesNoteAnchor(diff, annotations.comparison, files.get(note.path), note),
      ),
    };
  }, [annotations, diff]);
  const editor = useLineNotes(diff, review);
  const [draftVisible, showDraft] = useState(false);
  const draftCard = (editor.detached || !draftVisible) && (
    <ReviewDraft
      editor={editor}
      onReturn={(draft) => {
        selectFilePath(draft.path, draft);
      }}
    />
  );
  const standalone = review?.filePath !== undefined && selectedFilePath === undefined;
  const empty = !standalone && fileCount(diff) === 0 && props.empty !== undefined;
  const content = useRef<HTMLDivElement>(null);
  const columnId = useId();
  const columnTitleId = useId();

  const column = usePaneControls()?.fileColumn;
  const [revealedAt, setRevealedAt] = useState<{ pane: number; files: number }>();
  const [liveWidth, setLiveWidth] = useState<number>();
  const [paneWidth, setPaneWidth] = useState(0);

  useLayoutEffect(() => {
    if (!content.current || !probe.current) return;
    const firstRows = Math.max(
      1,
      Math.floor((content.current.clientHeight || DIFF_VIEWPORT_FALLBACK_HEIGHT_PX) / rowHeight),
    );
    setOpeningRows((previous) => previous ?? firstRows);
    const releasePane = observeElementResize(content.current, ([entry]) => {
      if (!entry) return;
      setPaneWidth(entry.contentRect.width);
      const rows = Math.floor(entry.contentRect.height / rowHeight);
      if (rows > 0) setOpeningRows((previous) => previous ?? rows);
    });
    return releasePane;
  }, [empty, rowHeight, props.paused]);
  const { minimumPx, maximumPx } = columnLimits(paneWidth, rootSize);
  const sizePx = Math.min(
    maximumPx,
    Math.max(minimumPx, liveWidth ?? column?.widthPx ?? defaultWidth),
  );
  const measureColumn = useCallback(
    (element: HTMLElement) =>
      columnLimits(element.parentElement?.getBoundingClientRect().width ?? 0, rootSize),
    [rootSize],
  );
  const autoFold = paneWidth > 0 && paneWidth - sizePx < 28 * rootSize;
  const showNarrowFiles = autoFold && revealedAt?.pane === paneWidth && revealedAt.files === sizePx;
  useLayoutEffect(() => {
    if (liveWidth === undefined && revealedAt && !showNarrowFiles) setRevealedAt(undefined);
  }, [showNarrowFiles, revealedAt, liveWidth]);
  const showFiles =
    !standalone &&
    !viewControls.hideFiles &&
    (liveWidth !== undefined || !autoFold || showNarrowFiles);
  const { folded, toggleFile, toggleAll } = modelViewState;
  const target = props.paused ? undefined : review?.target;
  const lookup = useMemo(
    () => [
      target?.path === review?.filePath &&
      target?.side === "added" &&
      diff.files.some((file) => file.path === target.path)
        ? target
        : undefined,
    ],
    [target, review?.filePath, diff],
  );
  const membership = useHunkLines(diff, lookup);
  const [onChange] = membership.matches;
  const clock = useBridgeClock();
  function openPicture(path: string, ordinal: number, change: DiffFileChange["kind"]): void {
    const comparison = diff.catalog?.comparison;
    if (comparison)
      props.view.openPicture?.(path, (signal) => comparison.picture(ordinal, change, signal));
  }
  function chooseFile(
    path: string | undefined,
    ordinal?: number,
    picture?: DiffFileChange["kind"],
  ): void {
    selectFilePath(path, undefined, ordinal);
    if (path && ordinal !== undefined && picture) openPicture(path, ordinal, picture);
  }
  const subject = useMemo(() => ({ diff, selectedFilePath }), [diff, selectedFilePath]);
  // A tool can name an unchanged line outside the patch. Keep the file selected and
  // show its working copy until the reader switches back to the patch.
  const outsidePatch = useMemo(() => {
    if (!target || target.path !== review?.filePath || target.side !== "added") return false;
    const file = diff.files.find((item) => item.path === target.path);
    return (
      file !== undefined &&
      file.change.kind !== "deleted" &&
      !file.binary &&
      !file.unreadable &&
      !file.patchUnavailable &&
      onChange === false
    );
  }, [diff, target, review?.filePath, onChange]);
  const isSingleFile = standalone || outsidePatch || fileCount(diff) === 1;
  // Notes shares the pinned visit. Let membership and width finish, without
  // mounting the patch rows, file list, draft controls or toolbar.
  if (props.paused)
    return <div className="meridian-diff-pane__measure" ref={probe} aria-hidden="true" />;
  if (empty) {
    return (
      <div className="meridian-diff-pane__empty-state">
        {draftCard}
        <Nothing kind="empty" placement="block" title={props.empty} />
      </div>
    );
  }

  return (
    // Its own column inside the chrome's body box: the toolbar, then the list-and-rows pair
    // filling the remaining height.
    <div className="meridian-diff-pane">
      {draftCard}
      {failure && <InlineRefusal {...failure} onTryAgain={props.reload} />}
      {membership.failure && (
        <InlineRefusal
          {...membership.failure}
          onTryAgain={diff.catalog?.comparison.lost.aborted ? props.reload : membership.retry}
        />
      )}
      {!standalone && (
        <DiffToolbar
          controls={viewControls}
          showFiles={showFiles}
          toggleFiles={() => {
            setRevealedAt(autoFold && !showFiles ? { pane: paneWidth, files: sizePx } : undefined);
            viewControls.setHideFiles(showFiles);
          }}
          folded={allFolded}
          toggleAll={toggleAll}
          foldSlot={props.foldSlot}
        />
      )}
      <div ref={content} className="meridian-diff-pane__content">
        <div className="meridian-diff-pane__measure" ref={probe} aria-hidden="true" />
        {!standalone && (
          <div
            id={columnId}
            hidden={!showFiles}
            className="meridian-diff-pane__column"
            style={{ width: sizePx || undefined }}
          >
            <span id={columnTitleId} className="meridian-visually-hidden">
              Changed files
            </span>
            <DiffFileList
              diff={initial}
              session={props.paused || review?.checking ? undefined : review?.session.session}
              onMove={navigation.interrupt}
              reload={props.reload}
              selectedFilePath={selectedFilePath}
              onSelectFilePath={chooseFile}
            />
            {column && sizePx > 0 && (
              <PaneEdge
                controls={columnId}
                labelledBy={columnTitleId}
                growKey="ArrowRight"
                measureLimits={measureColumn}
                onPreview={setLiveWidth}
                onSet={column.setWidth}
              />
            )}
          </div>
        )}
        <ErrorBoundary
          clock={clock}
          subjectKey={subject}
          regionName={isSingleFile ? "change" : paneRegionName("diff")}
          itemFailure={isSingleFile ? "inline" : undefined}
        >
          {review?.filePath && (standalone || outsidePatch) ? (
            <ProjectFile
              key={review.fileVisit}
              session={review.session}
              source={review.comparison}
              comparison={diff}
              path={review.filePath}
              line={target?.line}
              {...(!standalone && { showChanges: () => chooseFile(review.filePath) })}
            />
          ) : (
            openingRows !== undefined && (
              <DiffRenderer
                navigation={diff.catalog ? navigation : undefined}
                reload={props.reload}
                model={diff}
                openPicture={props.view.openPicture && openPicture}
                editor={editor}
                onDraftVisible={showDraft}
                visit={modelViewState.visit}
                jump={modelViewState.jump}
                selectFile={chooseFile}
                bridge={props.view.bridge}
                source={props.source}
                review={review}
                folded={folded}
                toggleFile={toggleFile}
                viewMode={viewControls.viewMode}
                label={`Diff, ${diff.baseRef} to ${diff.headRef}`}
              />
            )
          )}
        </ErrorBoundary>
      </div>
    </div>
  );
}

function columnLimits(paneWidth: number, rootSize: number): PaneEdgeLimits {
  const maximumPx = paneWidth * 0.3;
  return { minimumPx: Math.min(maximumPx, 8 * rootSize), maximumPx };
}
