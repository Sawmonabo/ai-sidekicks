import { useCallback, useLayoutEffect, useMemo, useState } from "react";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useCodeSpanReader } from "#renderer/services/highlight/hooks/useCodeSpanReader.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { GapPages } from "../gap-pages.js";
import type { ReviewSource, ReviewVisit } from "../history.js";
import type { DiffFile, DiffModel } from "../model.js";
import {
  diffGapKey,
  expandGap,
  type GapSize,
  type DiffGapExpansion,
  type DiffGapRow,
} from "../rows/model.js";

/** Coordinates survive an identical read. A fresh source always owns fresh pages. */
export function useDiffGaps(
  model: DiffModel,
  visit: ReviewVisit | undefined,
  source: ReviewSource | undefined,
  bridge: PlatformBridge | undefined,
): {
  readonly expansion: DiffGapExpansion;
  readonly totals: ReadonlyMap<NonNullable<DiffFile["gap"]>, GapSize>;
  readonly pages: GapPages | undefined;
  readonly expand: (row: DiffGapRow, direction: "up" | "down" | number, step: number) => void;
} {
  const reader = useCodeSpanReader();
  const sessionId = source && "sessionId" in source ? source.sessionId : undefined;
  const { value: totals, publish } = useSubjectScopedState<
    ReadonlyMap<NonNullable<DiffFile["gap"]>, GapSize>
  >(visit ?? model, undefined, () => new Map());
  const [failure, setFailure] = useState<{ words: string }>();
  useAnnounceWhenChanged(failure?.words, "assertive", { attempt: failure });
  const pages = useMemo(() => {
    if (!bridge || !sessionId) return;
    return new GapPages(
      bridge,
      reader,
      sessionId,
      (file, size) => {
        const gap = file.gap;
        if (!gap) return;
        publish((current) => {
          const known = current.get(gap);
          if (known?.unavailable) return current;
          if (size.unavailable) return new Map(current).set(gap, size);
          if (
            known?.total === size.total &&
            [...size.pieces].every(([line, count]) => known.pieces.get(line) === count)
          )
            return current;
          const pieces = new Map(known?.pieces);
          for (const [line, count] of size.pieces) pieces.set(line, count);
          return new Map(current).set(gap, { total: size.total, pieces });
        });
      },
      (words) => setFailure({ words }),
    );
  }, [bridge, reader, sessionId, publish]);
  useLayoutEffect(() => {
    const retained = new Set(model.files.map((file) => file.gap));
    publish((current) => {
      if ([...current.keys()].every((file) => retained.has(file))) return current;
      return new Map([...current].filter(([file]) => retained.has(file)));
    });
  }, [model, publish]);
  const active = useMemo(() => {
    if (model.catalog) return;
    const keys = new Set<string>();
    for (const file of model.files) {
      if (file.gap && totals.get(file.gap)?.unavailable) continue;
      file.hunks.forEach((hunk, index) => {
        if (hunk.gap || hunk.precedingContext.length) keys.add(diffGapKey(file, index));
      });
      if (file.tail) keys.add(diffGapKey(file, file.hunks.length));
    }
    return keys;
  }, [model, totals]);
  const [expansion, setExpansion] = useState<DiffGapExpansion>(() => visit?.gaps ?? new Map());
  useLayoutEffect(() => {
    // An evicted batch still owns its expanded ranges. Only the mounted
    // checkpoints can enumerate all of its keys.
    if (!active || model.files.some((file) => file.gap && file.hunks.some((hunk) => hunk.batch))) {
      visit?.rememberGaps(expansion);
      return;
    }
    const retained = new Map([...expansion].filter(([key]) => active.has(key)));
    if (retained.size !== expansion.size) setExpansion(retained);
    visit?.rememberGaps(retained);
  }, [visit, expansion, active, model]);
  const expand = useCallback((row: DiffGapRow, direction: "up" | "down" | number, step: number) => {
    setExpansion((current) => expandGap(current, row, direction, step));
  }, []);
  return { expansion, pages, totals, expand };
}
