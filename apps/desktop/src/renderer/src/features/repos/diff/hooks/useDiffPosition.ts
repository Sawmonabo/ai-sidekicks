import { useCallback, useLayoutEffect, useMemo, useRef } from "react";
import { useRowBand } from "./useRowBand.js";
import { DIFF_VIEWPORT_FALLBACK_HEIGHT_PX } from "../measures.js";
import { wideHashOf } from "#renderer/lib/text/hash.js";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import type { ReviewLayout, ReviewVisit } from "../history.js";
import type { DiffRowIndex } from "../rows/flat-index.js";
import type { DiffGapRow } from "../rows/model.js";
import type { ReviewJump } from "./useDiffModelViewState.js";

/** Position once per opening or explicit jump. A deep landing may need a tail
 * count, then an expansion, then its wrapped line's real height, in that order. */
export function useDiffPosition(
  index: DiffRowIndex,
  scroller: React.RefObject<HTMLDivElement | null>,
  visit: ReviewVisit | undefined,
  jump: ReviewJump | undefined,
  expand: (row: DiffGapRow, direction: number, step: number) => void,
) {
  const previous = useRef<{ index: DiffRowIndex; jump: ReviewJump | undefined }>(undefined);
  const position = useRef<ReviewLayout>({});
  const pending = useRef<Placement>(undefined);
  const opening = useMemo<ReviewLayout>(() => {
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
  const landing = useMemo(
    () => restore(index, opening) ?? (jump ? 0 : undefined),
    [index, opening, jump],
  );
  const destination =
    jump?.target && landing !== undefined && index.rowAt(landing)?.kind !== "file-header"
      ? landing
      : undefined;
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
  const screen = Math.max(
    1,
    Math.floor((virtualizer.scrollRect?.height || DIFF_VIEWPORT_FALLBACK_HEIGHT_PX) / height),
  );
  const remember = useCallback(() => {
    const element = virtualizer.scrollElement;
    if (pending.current || moving() || !element) return;
    const top = element.scrollTop;
    const item = virtualizer.getVirtualItemForOffset(top);
    if (item) position.current = positionOf(index, start + item.index, top - item.start);
  }, [index, moving, virtualizer, start]);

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
    const row = openingJump ? landing : stay ? undefined : restore(index, point);
    if (openingJump || before?.index !== index) pending.current = undefined;
    if (row !== undefined && (openingJump || before?.index !== index)) {
      const target = index.rowAt(row);
      const { line, piece, within: offset } = point;
      const reveal =
        target?.kind === "gap" && typeof line === "number" ? index.reveal(target, line) : undefined;
      const waiting =
        target?.kind === "probe" ||
        reveal !== undefined ||
        (target?.kind === "context" && typeof piece === "number" && piece > target.piece);
      position.current = point;
      const current = virtualizer.getVirtualItemForOffset(element.scrollTop);
      if (waiting || (typeof offset === "number" && offset > 0))
        pending.current = { index, row, point };
      if (openingJump || !current || start + current.index !== row) move({ row, within: 0 });
      if (reveal !== undefined && target?.kind === "gap") expand(target, reveal, screen);
    }
    const save = (): void => visit?.rememberPosition(position.current);
    const withdraw = pendingSaves.register(save);
    const interrupt = (): void => {
      pending.current = undefined;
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

  useLayoutEffect(() => advance(remember));

  const settle = useCallback(
    (rendered?: number, parts?: number) => {
      const held = pending.current;
      if (
        !held ||
        moving() ||
        held.index !== index ||
        (rendered !== undefined && rendered !== held.row)
      )
        return;
      const row = index.rowAt(held.row);
      const { within: offset, piece } = held.point;
      if (
        row?.kind === "probe" ||
        (row?.kind === "gap" && typeof held.point["line"] === "number") ||
        (row?.kind === "context" &&
          typeof piece === "number" &&
          Math.min(piece, (parts ?? Infinity) - 1) > row.piece)
      )
        return;
      const measurement = virtualizer.measurementsCache[held.row - start];
      const element = measurement && virtualizer.elementsCache.get(measurement.key);
      if (
        !measurement ||
        !element?.isConnected ||
        (row?.kind === "context" && !element.classList.contains("meridian-diff__row--line"))
      )
        return;
      const height = element.getBoundingClientRect().height;
      if (!height) return;
      pending.current = undefined;
      const clamped = Math.min(Math.max(0, height - 1), typeof offset === "number" ? offset : 0);
      virtualizer.scrollToOffset(measurement.start + clamped);
      position.current = positionOf(index, held.row, clamped);
    },
    [index, virtualizer, start, moving],
  );
  useLayoutEffect(() => settle());
  useLayoutEffect(() => () => visit?.rememberPosition(position.current), [visit]);
  return {
    destination,
    landing: landing === undefined ? undefined : landing - start,
    within,
    onContextReady: settle,
    virtualizer,
    screen,
    windowStart: start,
    jumpToEnd,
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
    const line = index.pairedLineFor(row) ?? index.lineFor(row);
    return { anchor, within, line: line.headLineNumber ?? -(line.baseLineNumber ?? 0) };
  }
  return "hunkIndex" in row
    ? { anchor, within, hunk: row.hunkIndex, ...(row.kind === "gap" && { gapStart: row.start }) }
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
  readonly point: ReviewLayout;
  readonly row: number;
  readonly index: DiffRowIndex;
}
