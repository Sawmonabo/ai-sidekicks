// Keep the virtualizer's own measurements bounded, even when a file has more rows than
// a browser can represent in one scroll box. Shift the measured band around the visible row.

import type { VirtualItem } from "@tanstack/react-virtual";
import { useLayoutEffect, useMemo, useRef, useState } from "react";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { useRowBand } from "./useRowBand.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import { FilePages } from "../components/StoredFile/pages.js";
import type { ComparedRow, VersionComparison } from "../components/StoredFile/version-reader.js";
import { SYNTAX_WINDOW_LINES } from "../syntax.js";

/** Both working and saved files provide indexed rows. */
export interface FileSource {
  readonly current: FilePages;
  readonly comparison?: VersionComparison;
  readonly line?: number | undefined;
  readonly reload?: () => void;
  /** Each successful refresh can recover a failed viewport, even with unchanged bytes. */
  readonly refreshed?: object;
}

/** Only the rows beside the viewport own decoded text. Scroll and line numbers are absolute. */
export function useFileWindow(
  source: FileSource,
  scroller: React.RefObject<HTMLDivElement | null>,
): Pick<ReturnType<typeof useRowBand>, "start" | "virtualizer" | "height" | "jump"> & {
  readonly items: readonly VirtualItem[];
  readonly loading: boolean;
  readonly widestNumber: number;
  readonly held: Band | undefined;
  readonly remember: () => void;
  readonly failure: ExtendedRefusal | undefined;
  readonly retry: () => void;
} {
  const { current, comparison, line } = source;
  const indexed = comparison ?? current;
  const total = indexed.rowCount;
  const requested =
    comparison?.openingRow ?? (line && line <= current.lineCount ? current.rowOf(line) : 0);
  const { virtualizer, start, height, move, moving, advance, jump, remeasure } = useRowBand(
    current,
    total,
    requested,
    scroller,
  );
  const position = useRef<Position | undefined>(undefined);

  function remember(): void {
    if (!source.reload || moving()) return;
    const offset = scroller.current?.scrollTop;
    if (offset === undefined) return;
    const first = virtualizer.getVirtualItemForOffset(offset);
    if (!first) return;
    position.current = {
      file: current,
      row: start + first.index,
      within: Math.max(0, offset - first.start),
      size: first.size,
    };
  }

  useLayoutEffect(() => {
    const before = position.current;
    if (source.reload && before && before.file !== current) {
      const row = current.correspondingRow(before.file, before.row);
      position.current = undefined;
      move({ row, within: before.within, restoring: true }, before.size);
    } else if (requested > 0 || start > 0) {
      move({ row: requested, within: 0 });
    }
    // A band shift is a continuation of this visit, never another opening.
  }, [current, comparison, requested, total]);

  useLayoutEffect(() => advance(remember));

  const items = virtualizer.getVirtualItems();
  const first = start + (items[0]?.index ?? 0);
  const end = start + (items.at(-1)?.index ?? -1) + 1;
  const from = first - (first % READ_ROWS);
  const until = Math.min(total, Math.ceil(end / READ_ROWS) * READ_ROWS);
  const [attempt, setAttempt] = useState(0);
  const revision = useMemo(
    () => ({ indexed, from, until, refreshed: source.refreshed }),
    [indexed, from, until, source.refreshed],
  );
  const { value: read } = useSubjectRead<Reading, Reading | undefined>(
    source.reload ? scroller : indexed,
    String(attempt),
    (_key, signal): Promise<Reading> | undefined => {
      if (
        read?.source === indexed &&
        read.first === from &&
        read.end === until &&
        read.reply.status === "served"
      ) {
        return undefined;
      }
      return readRows(indexed, from, until, signal);
    },
    { unsettled: () => undefined, settled: (result) => result },
    revision,
  );
  const held =
    read?.reply.status === "served" && (total === 0 || (end > read.first && first < read.end))
      ? read.reply.value
      : undefined;
  useLayoutEffect(() => {
    const pending = remeasure.current;
    if (!pending) return;
    if (scroller.current?.scrollTop !== pending.offset) {
      remeasure.current = undefined;
      return;
    }
    if (!held || read?.source !== current) return;
    const element = virtualizer.elementsCache.get(pending.row);
    if (!element?.isConnected) return;
    // The old line can still be drawn until the new page lands. Clamp once against
    // the replacement's actual height before the resize observer runs.
    remeasure.current = undefined;
    const size = element.getBoundingClientRect().height;
    if (size <= 0 || pending.within < size) return;
    const location = virtualizer.getOffsetForIndex(pending.row - start, "start");
    if (location) virtualizer.scrollToOffset(location[0] + Math.max(0, size - height));
    remember();
  });
  const visible = virtualizer.range;
  // The old band may still cover the overscan. It must not suppress the delayed loading
  // notice when the reader has already scrolled beyond the rows it contains.
  const loading =
    total > 0 &&
    (!held ||
      (visible !== null &&
        (start + visible.startIndex < held.first ||
          start + visible.endIndex >= held.first + held.rows.length)));
  return {
    items,
    loading,
    widestNumber: comparison?.widestNumber ?? current.lineCount,
    start,
    virtualizer,
    height,
    held,
    jump,
    remember,
    failure:
      read?.source === indexed &&
      read.first === from &&
      read.end === until &&
      read.reply.status === "refused"
        ? read.reply.refusal
        : undefined,
    retry: () => setAttempt((n) => n + 1),
  };
}

const READ_ROWS = SYNTAX_WINDOW_LINES;

interface Position {
  readonly row: number;
  readonly within: number;
  readonly file: FilePages;
  readonly size: number;
}

interface Reading {
  readonly source: FilePages | VersionComparison;
  readonly first: number;
  readonly end: number;
  readonly reply: DaemonReply<Band>;
}

interface Band {
  readonly first: number;
  readonly rows: readonly ComparedRow[];
}

async function readRows(
  source: FilePages | VersionComparison,
  first: number,
  end: number,
  signal: AbortSignal,
): Promise<Reading> {
  try {
    const rows =
      source instanceof FilePages
        ? (await source.rows(first, end, signal)).map((row) => ({
            ...row,
            change: "kept" as const,
          }))
        : await source.rows(first, end, signal);
    return { source, first, end, reply: { status: "served", value: { first, rows } } };
  } catch (error) {
    return {
      source,
      first,
      end,
      reply: { status: "refused", refusal: coerceToRefusal(error, "artifacts") },
    };
  }
}
