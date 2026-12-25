// One change set on screen: the toolbar, the changed-file list and the rows. Split from
// `DiffPane.tsx` so the view-state hooks do not run for addresses that hold no diff.

import "./DiffChangeSet.css";

import { useCallback, useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { ReviewAnnotations } from "../review.js";

import { PaneEdge } from "#renderer/components/PaneEdge/PaneEdge.js";
import { usePaneControls } from "#renderer/components/PaneFrame/usePaneControls.js";
import { useRootFontSizePx } from "#renderer/hooks/useRootFontSizePx.js";
import { observeElementResize } from "#renderer/lib/element-resize.js";
import { useLocalKeybinding } from "#renderer/registries/keybindings/hooks/useLocalKeybinding.js";
import { isEditableTarget } from "#renderer/lib/editable-target.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { ErrorBoundary } from "#renderer/components/ErrorBoundary/ErrorBoundary.js";
import { paneRegionName } from "#renderer/components/PaneFrame/PaneFrame.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { DiffFileList } from "./DiffFileList.js";
import { ProjectFile } from "./StoredFile/ProjectFile.js";
import { DiffRenderer } from "./DiffRenderer.js";
import { DiffToolbar } from "./DiffToolbar.js";
import { useDiffViewControls } from "../hooks/useDiffViewControls.js";
import { type DiffModel } from "../model.js";
import { useDiffModelViewState } from "../hooks/useDiffModelViewState.js";

/** What one change set is drawn from. */
export interface DiffChangeSetProps {
  readonly diff: DiffModel;
  readonly empty?: string;
  readonly review?: ReviewAnnotations | undefined;
}

/** The toolbar, changed-file list and rows of one diff, with the view state that diff owns. */
export function DiffChangeSet(props: DiffChangeSetProps): React.JSX.Element {
  const { diff } = props;
  const modelViewState = useDiffModelViewState(diff, props.review);
  const { selectedFilePath, selectFilePath, review } = modelViewState;
  const standalone = review?.filePath !== undefined && selectedFilePath === undefined;
  const empty = !standalone && diff.files.length === 0 && props.empty !== undefined;
  const content = useRef<HTMLDivElement>(null);
  const columnId = useId();
  const columnTitleId = useId();
  const probe = useRef<HTMLSpanElement>(null);
  const column = usePaneControls()?.fileColumn;
  const [filesPreference, setFilesPreference] = useState<boolean>();
  const [liveWidth, setLiveWidth] = useState<number>();
  const [paneWidth, setPaneWidth] = useState(0);
  const [defaultWidth, setDefaultWidth] = useState(0);
  const rootSize = useRootFontSizePx();
  const longestEntry = useMemo(
    () =>
      diff.files.reduce((longest, file) => {
        const text = file.counts
          ? `${file.path} +${file.counts.insertions} −${file.counts.deletions}`
          : file.path;
        return text.length > longest.length ? text : longest;
      }, ""),
    [diff],
  );
  useLayoutEffect(() => {
    if (!content.current || !probe.current) return;
    const releasePane = observeElementResize(content.current, ([entry]) => {
      if (entry) setPaneWidth(entry.contentRect.width);
    });
    const releaseProbe = observeElementResize(probe.current, ([entry]) => {
      if (entry) setDefaultWidth(entry.borderBoxSize[0]?.inlineSize ?? entry.contentRect.width);
    });
    return () => {
      releasePane();
      releaseProbe();
    };
  }, [empty]);
  const maximumPx = paneWidth * 0.3;
  const minimumPx = Math.min(maximumPx, 8 * rootSize);
  const sizePx = Math.min(maximumPx, Math.max(minimumPx, column?.widthPx ?? defaultWidth));
  const measureColumn = useCallback(
    () => ({ sizePx, minimumPx, maximumPx }),
    [sizePx, minimumPx, maximumPx],
  );
  const autoFold = review !== undefined && paneWidth > 0 && paneWidth - sizePx < 28 * rootSize;
  const showFiles = !standalone && (filesPreference ?? !autoFold);
  const { value: folded, publish: setFolded } = useSubjectScopedState<ReadonlySet<string>>(
    diff,
    undefined,
    () =>
      new Set(
        diff.files
          .filter((file) =>
            /(?:^|\/)(?:[^/]+\.lock|package-lock\.json|npm-shrinkwrap\.json|pnpm-lock\.yaml|bun\.lockb)$/iu.test(
              file.path,
            ),
          )
          .map((file) => file.path),
      ),
  );
  const target = review?.target;
  const path = target?.path ?? review?.filePath;
  const viewControls = useDiffViewControls();
  const clock = useBridgeClock();
  useLayoutEffect(() => {
    if (!path || !diff.files.some((file) => file.path === path)) return;
    setFolded((previous) => {
      const next = new Set(previous);
      next.delete(path);
      return next;
    });
  }, [diff, path, target, setFolded]);
  function toggleFile(path: string): void {
    setFolded((previous) => {
      const next = new Set(previous);
      if (next.has(path)) next.delete(path);
      else next.add(path);
      return next;
    });
  }
  const nextFile = useLocalKeybinding("review.nextFile");
  const previousFile = useLocalKeybinding("review.previousFile");
  function chooseFile(path: string | undefined): void {
    review?.cancelPendingOpen();
    selectFilePath(path);
  }
  function moveFile(event: React.KeyboardEvent<HTMLDivElement>): void {
    if (!review || event.repeat || isEditableTarget(event.target)) return;
    const forward = nextFile(event.nativeEvent);
    if (!forward && !previousFile(event.nativeEvent)) return;
    const index = diff.files.findIndex((file) => file.path === selectedFilePath);
    const next = index < 0 ? (forward ? 0 : diff.files.length - 1) : index + (forward ? 1 : -1);
    const file = diff.files[next];
    if (file) chooseFile(file.path);
    event.preventDefault();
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
      !file.hunks.some((hunk) => hunk.lines.some((line) => line.headLineNumber === target.line))
    );
  }, [diff, target, review?.filePath]);
  const isSingleFile = standalone || selectedFilePath !== undefined || diff.files.length === 1;
  if (empty) {
    return (
      <div className="meridian-diff-pane__empty-state">
        <Nothing kind="empty" placement="block" title={props.empty} />
      </div>
    );
  }

  return (
    // Its own column inside the chrome's body box: the toolbar, then the list-and-rows pair
    // filling the remaining height.
    <div className="meridian-diff-pane" onKeyDown={moveFile}>
      {!standalone && (
        <DiffToolbar
          controls={viewControls}
          showFiles={showFiles}
          toggleFiles={() => setFilesPreference(showFiles ? false : autoFold ? true : undefined)}
          folded={folded.size === diff.files.length}
          toggleAll={() =>
            setFolded(
              folded.size === diff.files.length
                ? new Set()
                : new Set(diff.files.map((file) => file.path)),
            )
          }
        />
      )}
      <div ref={content} className="meridian-diff-pane__content">
        <div className="meridian-diff-pane__measure" aria-hidden="true">
          <span ref={probe}>{longestEntry}</span>
        </div>
        {showFiles && (
          <div
            id={columnId}
            className="meridian-diff-pane__column"
            style={{ width: liveWidth ?? (sizePx || undefined) }}
          >
            <span id={columnTitleId} className="meridian-visually-hidden">
              Changed files
            </span>
            <DiffFileList
              diff={diff}
              selectedFilePath={selectedFilePath}
              onSelectFilePath={chooseFile}
            />
            {column && sizePx > 0 && (
              <PaneEdge
                controls={columnId}
                labelledBy={columnTitleId}
                growKey="ArrowRight"
                measure={measureColumn}
                onPreview={setLiveWidth}
                onSet={column.setWidth}
                onResizingChange={column.onResizingChange}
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
            <DiffRenderer
              key={review?.fileVisit}
              model={diff}
              review={review}
              folded={folded}
              toggleFile={toggleFile}
              shownFilePath={selectedFilePath}
              viewMode={viewControls.viewMode}
              expansion={modelViewState.expansion}
              onExpandGap={modelViewState.expandGapAt}
              label={`Diff, ${diff.baseRef} to ${diff.headRef}`}
            />
          )}
        </ErrorBoundary>
      </div>
    </div>
  );
}
