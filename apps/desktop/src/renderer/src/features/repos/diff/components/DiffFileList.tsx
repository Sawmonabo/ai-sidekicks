import "./DiffFileList.css";

import { useCallback, useId, useLayoutEffect, useRef, useState } from "react";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { watchSessionWorkspace } from "#renderer/services/daemon/session/workspace.js";
import { beginFolderDrag } from "#renderer/store/session/folder-drag.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { WindowedListRow } from "#renderer/components/WindowedListRow/WindowedListRow.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { useRowBand } from "../hooks/useRowBand.js";
import { useFileEntries, useFileList } from "../hooks/useFileList.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import {
  WINDOWED_ROW_MOVE_BY_KEY,
  useWindowedRovingIndex,
} from "#renderer/hooks/useWindowedRovingIndex.js";
import { DIFF_FILE_ROW_HEIGHT_PX } from "../measures.js";
import { useRootFontSizePx } from "#renderer/hooks/useRootFontSizePx.js";
import { HIDDEN_SELECTION_COPY } from "../file-entries.js";
import type { DiffModel } from "../model.js";
import { DiffFileEntryButton, type DiffFileEntryButtonProps } from "./DiffFileEntryButton.js";

/** What the changed-file list is drawn from. */
export interface DiffFileListProps {
  readonly diff: DiffModel;
  /** Only a live session comparison can supply a path to the composer. */
  readonly session?: SessionStore | undefined;
  readonly onMove?: () => void;
  readonly reload?: (() => void) | undefined;
  /** The last file chosen for navigation, or `undefined` at All files. */
  readonly selectedFilePath: string | undefined;
  readonly onSelectFilePath: DiffFileEntryButtonProps["onSelectFilePath"];
}

/** The filter and windowed list of a change set's changed files, with the reset row first. */
export function DiffFileList(props: DiffFileListProps): React.JSX.Element {
  const filterId = useId();
  const [filterText, publishFilterText] = useState("");
  const scrollerRef = useRef<HTMLDivElement | null>(null);
  const scrollerScrollbarRef = useDrawOverlayScrollbar(scrollerRef);
  const rowHeight = Math.max(DIFF_FILE_ROW_HEIGHT_PX, Math.ceil(1.5 * useRootFontSizePx()));
  const { list, position } = useFileList(props.diff, filterText, props.selectedFilePath);
  const { matchCount } = list;
  const rowCount = (matchCount ?? 0) + 1;
  const currentIndex = position.index;
  const { value: keyboardAnchor, publish: claim } = useSubjectScopedState<number | undefined>(
    list,
    props.selectedFilePath,
    () => undefined,
  );
  const openingIndex = keyboardAnchor ?? currentIndex ?? 0;
  const {
    virtualizer: entryWindow,
    start,
    advance,
    move,
  } = useRowBand(list, rowCount, openingIndex, scrollerRef, undefined, rowHeight);
  useLayoutEffect(() => advance(() => undefined));
  const virtualRows = entryWindow.getVirtualItems();
  const entries = useFileEntries(
    list,
    start + (virtualRows[0]?.index ?? 0),
    start + (virtualRows.at(-1)?.index ?? 0),
  );
  // Folder headings add height to their first button without becoming keyboard stops.
  // Test the flat height so grouping cannot keep itself active after the column grows.
  const grouped = rowCount * rowHeight > (entryWindow.scrollRect?.height ?? Infinity);
  useLayoutEffect(() => {
    entryWindow.measure();
  }, [entryWindow, rowHeight, grouped, list]);
  const headings = new Map<number, string>();
  if (grouped) {
    for (const row of virtualRows) {
      const index = start + row.index;
      const entry = entries.at(index);
      if (entry?.kind !== "file") continue;
      const folder = parentDirectory(entry.path);
      const prior = entries.at(index - 1);
      if (folder && (prior?.kind !== "file" || parentDirectory(prior.path) !== folder))
        headings.set(index, folder);
    }
  }
  useLayoutEffect(() => {
    for (const row of virtualRows) {
      if (!entries.at(start + row.index)) continue;
      const height = headings.has(start + row.index) ? rowHeight * 2 : rowHeight;
      if (row.size !== height) entryWindow.resizeItem(row.index, height);
    }
  });
  const failure = list.failure ?? position.failure ?? entries.failure;
  // Programmatic selection reveals once. Scrolling past that row must leave
  // the nearest mounted stop in place until another keyboard or selection move.
  const revealed = useRef<{ list: object; row: number }>(undefined);
  const revealRow = useCallback(
    (row: number) => {
      if (revealed.current?.list === list && revealed.current.row === row) return;

      revealed.current = { list, row };
      if (row < start || row >= start + entryWindow.options.count) move({ row, within: 0 });
      else entryWindow.scrollToIndex(row - start, { align: "auto" });
    },
    [move, entryWindow, start, list],
  );
  useLayoutEffect(() => {
    if (keyboardAnchor === undefined && (currentIndex !== undefined || position.hidden))
      revealRow(openingIndex);
  }, [list, openingIndex, currentIndex, position.hidden, keyboardAnchor]);
  // One tab stop with arrow keys inside it. The drawn sequence is the move's identity: the
  // filter can shrink the set under a move, and a stale index addresses another file or none.
  const { activeIndex, onKeyDown } = useWindowedRovingIndex({
    rowCount,
    anchorIndex: openingIndex,
    containerRef: scrollerRef,
    revealIndex: revealRow,
    rowSetIdentity: list,
    windowRevision: virtualRows,
  });

  return (
    <div className="meridian-diff-files">
      <label className="meridian-diff-files__filter" htmlFor={filterId}>
        <Glyph name="search" />
        <span className="meridian-visually-hidden">Filter changed files</span>
        <input
          id={filterId}
          type="search"
          className="meridian-diff-files__filter-input"
          placeholder="Filter files"
          value={filterText}
          onChange={(changeEvent) => {
            publishFilterText(changeEvent.target.value);
          }}
        />
      </label>
      <div className="meridian-diff-files__scroller" ref={scrollerScrollbarRef}>
        {/* Only the measured band contributes to the scroll box. */}
        <ul
          className="meridian-diff-files__list"
          aria-busy={matchCount === undefined && !failure}
          style={
            {
              blockSize: entryWindow.getTotalSize(),
              "--meridian-diff-file-row-height": `${String(rowHeight)}px`,
            } as React.CSSProperties
          }
          onKeyDown={(event) => {
            if (!WINDOWED_ROW_MOVE_BY_KEY[event.key]) return;
            props.onMove?.();
            claim(openingIndex);
            revealed.current = undefined;
            onKeyDown(event);
          }}
        >
          {virtualRows.map((virtualRow) => {
            const index = start + virtualRow.index;
            const entry = entries.at(index);
            const heading = headings.get(index);
            return (
              // Each row says how long the list is and where it sits, since the window mounts
              // only a slice. The tab stop is the button inside, not the `<li>`: the row is
              // told which row is active and delegates the stop through the renderer form, as
              // `focus()` on an `<li>` without `tabindex` is a no-op in Chromium.
              <WindowedListRow
                as="li"
                key={index}
                className="meridian-diff-files__row"
                rowIndex={index}
                totalRowCount={rowCount}
                isTabbable={index === activeIndex}
                style={{ transform: `translateY(${String(virtualRow.start)}px)` }}
              >
                {(targetProps) => (
                  <>
                    {heading && (
                      <FolderHeading
                        path={heading}
                        session={props.session}
                        checkout={props.diff.checkout}
                      />
                    )}
                    <DiffFileEntryButton
                      grouped={grouped}
                      entry={entry}
                      failed={!!failure}
                      isSelected={index === currentIndex}
                      onSelectFilePath={props.onSelectFilePath}
                      {...targetProps}
                    />
                  </>
                )}
              </WindowedListRow>
            );
          })}
        </ul>
      </div>
      {failure && <InlineRefusal {...failure} onTryAgain={props.reload} />}
      {matchCount === 0 ? (
        <p className="meridian-diff-files__no-match">No changed file matches that filter</p>
      ) : null}
      {position.hidden ? (
        <p className="meridian-diff-files__hidden-selection">{HIDDEN_SELECTION_COPY}</p>
      ) : null}
    </div>
  );
}

function FolderHeading({
  path,
  session,
  checkout,
}: {
  readonly path: string;
  readonly session: SessionStore | undefined;
  readonly checkout: DiffModel["checkout"];
}): React.JSX.Element {
  const finish = useRef<(() => void) | undefined>(undefined);
  const cancel = useCallback(() => {
    finish.current?.();
    finish.current = undefined;
  }, []);
  useLayoutEffect(() => cancel, [cancel, session, checkout, path]);
  return (
    <span
      role="heading"
      aria-level={3}
      className="meridian-diff-files__folder"
      draggable={!!session && !!checkout}
      onDragStart={(event) => {
        if (!session || !checkout) return;
        cancel();
        const end = beginFolderDrag(session, checkout, path, event.dataTransfer);
        const stop = watchSessionWorkspace(session, cancel);
        finish.current = () => {
          end();
          stop();
        };
      }}
      onDragEnd={cancel}
    >
      <bdi>{path}</bdi>
    </span>
  );
}

function parentDirectory(path: string): string {
  const slash = path.lastIndexOf("/");
  return slash < 0 ? "" : path.slice(0, slash);
}
