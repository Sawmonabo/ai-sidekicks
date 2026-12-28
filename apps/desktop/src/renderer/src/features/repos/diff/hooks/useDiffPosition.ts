import { useCallback, useLayoutEffect, useMemo, useRef, useState } from "react";
import { useRowBand } from "./useRowBand.js";
import { observeElementResize } from "#renderer/lib/element-resize.js";
import { DIFF_VIEWPORT_FALLBACK_HEIGHT_PX } from "../measures.js";
import { wideHashOf } from "#renderer/lib/text/hash.js";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import type { ReviewLayout, ReviewVisit } from "../history.js";
import { hunkOrdinal, type DiffRowIndex } from "../rows/flat-index.js";
import type { DiffGapRow } from "../rows/model.js";
import type { FileNavigation } from "./useCatalogWindow.js";
import type { ReviewJump } from "./useDiffModelViewState.js";

/** Position once per opening or explicit jump. A deep landing may need a tail
 * count, then an expansion, then its wrapped line's real height, in that order. */
export function useDiffPosition(
  index: DiffRowIndex,
  scroller: React.RefObject<HTMLDivElement | null>,
  visit: ReviewVisit | undefined,
  jump: ReviewJump | undefined,
  expand: (row: DiffGapRow, direction: number, step: number) => void,
  navigation?: FileNavigation,
): Pick<ReturnType<typeof useRowBand>, "moving" | "virtualizer"> & {
  readonly destination: number | undefined;
  readonly headerHeight: number;
  readonly measureRow: (row: number) => React.RefCallback<HTMLDivElement> | undefined;
  readonly landing: number | undefined;
  readonly within: number;
  readonly onContextReady: (rendered?: number, parts?: number) => void;
  readonly screen: number;
  readonly windowStart: number;
  readonly jumpToEnd: ReturnType<typeof useRowBand>["jump"];
  readonly prepareFold: (fileIndex: number) => void;
} {
  const motion = useRef(navigation);
  useLayoutEffect(() => {
    motion.current = navigation;
  });
  const previous = useRef<{ index: DiffRowIndex; jump: ReviewJump | undefined }>(undefined);
  const position = useRef<ReviewLayout>({});
  const pending = useRef<Placement>(undefined);
  const foldedHeader = useRef<number | string | undefined>(undefined);
  const opening = useMemo<ReviewLayout>(() => {
    if (jump?.saved) return jump.saved;
    if (!jump) {
      const { anchor, line, hunk, within, piece, gapStart } = visit?.layout ?? {};
      return {
        ...(typeof anchor === "string" && { anchor }),
        ...(typeof line === "number" && { line }),
        ...(typeof hunk === "number" && { hunk }),
        ...(typeof within === "number" && { within }),
        ...(typeof piece === "number" && { piece }),
        ...(typeof gapStart === "number" && { gapStart }),
      };
    }
    if (!jump.path) return {};
    const target = jump.target;
    return {
      anchor: wideHashOf([jump.path]),
      ...(target && { line: target.side === "added" ? target.line : -target.line }),
    };
  }, [jump, visit]);
  const [refined, setRefined] = useState<{
    index: DiffRowIndex;
    point: ReviewLayout;
    row: number;
  }>();
  if (refined && (refined.index !== index || refined.point !== opening)) setRefined(undefined);
  const landing = useMemo(
    () =>
      refined?.index === index && refined.point === opening
        ? refined.row
        : jump?.end
          ? index.rowCount - 1
          : (restore(index, opening) ?? (jump ? 0 : undefined)),
    [index, opening, jump, refined],
  );
  const targetRow = jump?.target && landing !== undefined ? index.rowAt(landing) : undefined;
  const body = targetRow?.kind === "file-header" ? undefined : targetRow;
  const destination = body && landing;
  const targetHeader = body && index.rowIndexOfFile(body.fileIndex);
  const within = typeof opening["within"] === "number" ? opening["within"] : 0;

  const identify = useCallback((position: number) => index.measurementKey(position), [index]);
  const {
    virtualizer,
    start,
    height,
    move,
    moving,
    advance,
    jump: jumpToEnd,
  } = useRowBand(index, index.rowCount, landing ?? 0, scroller, identify);
  // The virtualizer owns every in-band measurement. Only the retained header of
  // a deep line jump can sit outside that band and still affect the scroll limit.
  const [retainedHeight, setRetainedHeight] = useState(0);
  const measureRetained = useCallback((element: HTMLDivElement | null) => {
    if (!element) return;
    const measure = (): void => setRetainedHeight(element.getBoundingClientRect().height);
    measure();
    const release = observeElementResize(element, measure);
    return () => {
      release();
      setRetainedHeight(0);
    };
  }, []);
  const headerHeight =
    targetHeader === undefined
      ? 0
      : targetHeader < start
        ? retainedHeight
        : (virtualizer.itemSizeCache.get(index.measurementKey(targetHeader)) ?? height);
  function measureRow(row: number) {
    if (row >= start) return virtualizer.measureElement;
    return row === targetHeader ? measureRetained : undefined;
  }
  const screen = Math.max(
    1,
    Math.floor((virtualizer.scrollRect?.height || DIFF_VIEWPORT_FALLBACK_HEIGHT_PX) / height),
  );
  const remember = useCallback(() => {
    const element = virtualizer.scrollElement;
    if (pending.current || moving() || !element) return;
    const top = element.scrollTop;
    const item = virtualizer.getVirtualItemForOffset(top);
    if (item) {
      const row = start + item.index;
      position.current = positionOf(index, row, top - item.start);
      const file = index.rowAt(row);
      const path = file && index.model.files[file.fileIndex]?.path;
      if (path && index.source.catalog) index.source.catalog.anchor = path;
    }
  }, [index, moving, virtualizer, start]);

  function prepareFold(fileIndex: number): void {
    const element = scroller.current;
    if (!element) return;
    const top = virtualizer.getVirtualItemForOffset(element.scrollTop);
    const header = index.rowIndexOfFile(fileIndex);
    if (!top || header === undefined) return;
    if (start + top.index === header && element.scrollTop <= top.start) return;
    if (index.rowAt(start + top.index)?.fileIndex !== fileIndex) return;
    // Folding a pinned file can remove even the band that holds keyboard focus.
    // Return to its header instead of restoring a line or gap that just disappeared.
    pending.current = undefined;
    position.current = positionOf(index, header, 0);
    foldedHeader.current = index.measurementKey(header);
    element.focus({ preventScroll: true });
  }

  useLayoutEffect(() => {
    const element = virtualizer.scrollElement;
    if (!element || !index.rowCount) return;
    const before = previous.current;
    previous.current = { index, jump };
    const openingJump = !before || Boolean(jump && before.jump !== jump);
    const point = openingJump ? opening : (pending.current?.point ?? position.current);
    // A downward expansion at the very top replaces the pressed control
    // with new rows. Keep the first of those rows at the same screen offset.
    const stay =
      !openingJump && before?.index.model === index.model && typeof point["hunk"] === "number";
    const projectionOnly =
      before?.index.source === index.source &&
      before.index.model !== index.model &&
      before.index.rowCount === index.rowCount &&
      !pending.current;
    // End follows the last file through a directory, its final band and any
    // trailing context probe. Manual movement withdraws that intent immediately.
    const end = openingJump ? !!jump?.end : !!pending.current?.end;
    const row = end
      ? index.rowCount - 1
      : openingJump
        ? landing
        : stay || projectionOnly
          ? undefined
          : restore(index, point);
    if (openingJump || before?.index !== index) pending.current = undefined;
    if (row !== undefined && (openingJump || before?.index !== index)) {
      const target = index.rowAt(row);
      const { line, piece, within: offset } = point;
      const reveal =
        target?.kind === "gap" && typeof line === "number" ? index.reveal(target, line) : undefined;
      const waiting =
        (end &&
          target?.kind !== "file-header" &&
          target &&
          index.model.files[target.fileIndex]?.hunks[0]?.batch?.deferred) ||
        target?.kind === "probe" ||
        (target?.kind === "line" &&
          (end || Boolean(index.model.files[target.fileIndex]?.hunks[target.hunkIndex]?.batch))) ||
        (target?.kind === "line" &&
          typeof line === "number" &&
          Boolean(
            index.model.files[target.fileIndex]?.hunks[target.hunkIndex]?.pages?.mixed(
              target.lineIndex,
            ),
          )) ||
        reveal !== undefined ||
        (target?.kind === "context" && typeof piece === "number" && piece > target.piece);
      position.current = point;
      const current = virtualizer.getVirtualItemForOffset(element.scrollTop);
      const belowHeader =
        point === opening && Boolean(jump?.target) && target?.kind !== "file-header";
      if (waiting || belowHeader || (typeof offset === "number" && offset > 0))
        pending.current = { index, row, point, belowHeader, end };
      if (
        openingJump ||
        end ||
        foldedHeader.current !== undefined ||
        !current ||
        start + current.index !== row
      )
        move({ row, within: 0, end });
      if (reveal !== undefined && target?.kind === "gap") expand(target, reveal, screen);
    }
    const save = (): void => {
      if (!motion.current?.restoring) visit?.rememberPosition(position.current);
    };
    const withdraw = pendingSaves.register(save);
    const interrupt = (event: Event): void => {
      if (
        event instanceof KeyboardEvent &&
        !["ArrowDown", "ArrowUp", "PageDown", "PageUp", "Home", "End", " "].includes(event.key)
      )
        return;
      motion.current?.interrupt();
      pending.current = undefined;
      foldedHeader.current = undefined;
      remember();
    };
    element.addEventListener("scroll", remember);
    element.addEventListener("scrollend", save);
    element.addEventListener("wheel", interrupt);
    element.addEventListener("pointerdown", interrupt);
    element.addEventListener("keydown", interrupt);
    return () => {
      element.removeEventListener("wheel", interrupt);
      element.removeEventListener("pointerdown", interrupt);
      element.removeEventListener("keydown", interrupt);
      element.removeEventListener("scroll", remember);
      element.removeEventListener("scrollend", save);
      withdraw();
    };
  }, [index, virtualizer, move, start, remember, visit, jump, landing, opening, expand, screen]);

  useLayoutEffect(() => {
    advance(remember);
    const header = foldedHeader.current;
    const element = scroller.current;
    if (header === undefined || moving() || !element) return;
    if (element.ownerDocument.activeElement !== element) {
      foldedHeader.current = undefined;
      return;
    }
    const row = virtualizer.elementsCache.get(header);
    const fold = row?.querySelector<HTMLButtonElement>("button[aria-expanded]");
    if (fold?.isConnected) {
      foldedHeader.current = undefined;
      fold.focus({ preventScroll: true });
    }
  });

  const settle = useCallback(
    (rendered?: number, parts?: number) => {
      const held = pending.current;
      if (!held && rendered !== undefined) remember();
      if (
        !held ||
        moving() ||
        held.index !== index ||
        (rendered !== undefined && rendered !== held.row)
      )
        return;
      const row = index.rowAt(held.row);
      if (row?.kind === "line" && typeof held.point["line"] === "number") {
        const exact = restore(index, held.point);
        if (exact !== undefined && exact > held.row) {
          pending.current = { ...held, row: exact };
          setRefined({ index, point: held.point, row: exact });
          move({ row: exact, within: 0 });
          return;
        }
      }
      const { within: offset, piece } = held.point;
      const measurement = virtualizer.measurementsCache[held.row - start];
      const element = measurement && virtualizer.elementsCache.get(measurement.key);
      if (!measurement || !element?.isConnected) return;
      const waiting =
        row?.kind === "probe" ||
        (row?.kind === "line" && !element.classList.contains("meridian-diff__row--line")) ||
        (row?.kind === "gap" && typeof held.point["line"] === "number") ||
        (row?.kind === "context" &&
          (!element.classList.contains("meridian-diff__row--line") ||
            (typeof piece === "number" && Math.min(piece, (parts ?? Infinity) - 1) > row.piece)));
      if (held.end) {
        if (waiting || (row && index.model.files[row.fileIndex]?.hunks[0]?.batch?.deferred)) return;
        pending.current = undefined;
        virtualizer.scrollToIndex(held.row - start, { align: "end" });
        remember();
        return;
      }
      if (held.belowHeader) {
        // Explicit jumps keep the target (including a pending read or retry) clear of
        // the wrapped header. Saved offsets already describe the scroller itself.
        const header = element.closest('[role="rowgroup"]')?.firstElementChild;
        const top = Math.max(0, measurement.start - (header?.getBoundingClientRect().height ?? 0));
        if (Math.abs((virtualizer.scrollElement?.scrollTop ?? 0) - top) > 1)
          virtualizer.scrollToOffset(top);
        if (!waiting) pending.current = undefined;
        remember();
        return;
      }
      if (waiting) return;
      const height = element.getBoundingClientRect().height;
      if (!height) return;
      pending.current = undefined;
      const clamped = Math.min(Math.max(0, height - 1), typeof offset === "number" ? offset : 0);
      virtualizer.scrollToOffset(measurement.start + clamped);
      position.current = positionOf(index, held.row, clamped);
    },
    [index, virtualizer, start, moving, remember, move],
  );
  useLayoutEffect(() => settle());
  useLayoutEffect(
    () => () => {
      if (!motion.current?.restoring) visit?.rememberPosition(position.current);
    },
    [visit],
  );
  return {
    destination,
    moving,
    headerHeight,
    measureRow,
    landing: landing === undefined ? undefined : landing - start,
    within,
    onContextReady: settle,
    virtualizer,
    screen,
    windowStart: start,
    jumpToEnd,
    prepareFold,
  };
}

/** A positive coordinate belongs to the head. A negative coordinate names the removed side. */
function positionOf(index: DiffRowIndex, first: number, offset: number): ReviewLayout {
  const row = index.rowAt(first);
  const file = row && index.model.files[row.fileIndex];
  if (!row || !file) return {};
  const anchor = wideHashOf([file.path]);
  const within = Math.max(0, Math.floor(offset));
  if (row.kind === "context") return { anchor, within, line: row.head, piece: row.piece };
  if (row.kind === "line") {
    const line = index.signed(row);
    if (!line) return { anchor, within, hunk: hunkOrdinal(file, row.hunkIndex) };
    return {
      anchor,
      within,
      ...(row.piece && { piece: row.piece }),
      ...(line && { line }),
    };
  }
  return "hunkIndex" in row
    ? {
        anchor,
        within,
        hunk: hunkOrdinal(file, row.hunkIndex),
        ...(row.kind === "gap" && { gapStart: row.start }),
      }
    : { anchor, within };
}

function restore(index: DiffRowIndex, saved: ReviewLayout): number | undefined {
  const { anchor, line, hunk, piece, gapStart } = saved;
  if (!anchor) return;
  const file = index.model.files.findIndex((entry) => wideHashOf([entry.path]) === anchor);
  return (
    index.locate(
      file,
      typeof line === "number" ? line : undefined,
      typeof hunk === "number" ? hunk : undefined,
      typeof piece === "number" ? piece : 0,
      typeof gapStart === "number" ? gapStart : undefined,
    ) ?? index.rowIndexOfFile(file)
  );
}

interface Placement {
  readonly end: boolean;
  readonly belowHeader: boolean;
  readonly point: ReviewLayout;
  readonly row: number;
  readonly index: DiffRowIndex;
}
