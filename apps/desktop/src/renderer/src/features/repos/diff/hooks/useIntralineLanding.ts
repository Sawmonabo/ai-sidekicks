import { useCallback, useMemo, useSyncExternalStore } from "react";

import type { IntralineSegmentCache } from "../intraline/segment-cache.js";
import type { DiffLineRow, DiffRow } from "../rows/model.js";

/** Follow a committed line by address. A scroll can allocate a fresh row for the same line. */
export function useIntralineLanding(cache: IntralineSegmentCache | undefined, row: DiffRow): void {
  const line = row.kind === "line" && row.source === "hunk-body" ? row : undefined;
  const fileIndex = row.fileIndex;
  const hunkIndex = line?.hunkIndex;
  const lineIndex = line?.lineIndex;
  const address = useMemo<DiffLineRow | undefined>(
    () =>
      hunkIndex === undefined || lineIndex === undefined
        ? undefined
        : { kind: "line", source: "hunk-body", fileIndex, hunkIndex, lineIndex },
    [fileIndex, hunkIndex, lineIndex],
  );
  const subscribe = useCallback(
    (listener: () => void) =>
      cache && address ? cache.subscribe(address, listener) : () => undefined,
    [cache, address],
  );
  useSyncExternalStore(subscribe, () => (address ? cache?.landingFor(address) : undefined));
}
