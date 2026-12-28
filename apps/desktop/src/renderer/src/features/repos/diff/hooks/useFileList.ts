import { useMemo } from "react";
import { DIFF_FILE_GROUP } from "@ai-sidekicks/contracts/git/local";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { comparisonReadFailure } from "#renderer/services/daemon/session/comparison.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { groupStart } from "../catalog.js";
import {
  changedFileEntry,
  diffFileListReading,
  pathFilter,
  selectedEntryRow,
  type DiffFileListEntry,
} from "../file-entries.js";
import { fileCount, type DiffModel, type FileCatalog } from "../model.js";
import { catalogFile } from "../read-model.js";

/** One count per source group is enough for arbitrary seeks into a filtered list.
 * Unfiltered lists already have exact ranks in the comparison. */
export function useFileList(
  diff: DiffModel,
  text: string,
  selected: string | undefined,
): { readonly list: List; readonly position: Position } {
  const clock = useClock();
  const source = useMemo(() => {
    const catalog = diff.catalog;
    if (!catalog || fileCount(diff) === diff.files.length) return diffFileListReading(diff, text);
    return {
      catalog,
      matches: pathFilter(text),
      matchCount: text.trim() ? undefined : catalog.count,
    };
  }, [diff, text]);
  const { value: list } = useSubjectRead<List, List>(
    source,
    undefined,
    (_key, signal) => {
      if (!("catalog" in source) || source.matchCount !== undefined) return;
      return (async () => {
        try {
          const prefix = [0];
          let count = 0;
          for await (const group of source.catalog.scan(clock, signal)) {
            for (const { file } of group.files) if (source.matches(file)) count++;
            prefix.push(count);
          }
          return { ...source, prefix, matchCount: count };
        } catch (error) {
          return { ...source, failure: comparisonReadFailure(error) };
        }
      })();
    },
    { unsettled: () => source, settled: (value) => value },
  );
  const { value: position } = useSubjectRead<Position, Position>(
    list,
    selected,
    (_key, signal) => {
      const { catalog, prefix } = list;
      if (
        !selected ||
        !catalog ||
        list.matchCount === undefined ||
        !list.matches?.({ path: selected })
      )
        return;
      return (async () => {
        try {
          const ordinal = await catalog.find(selected, signal);
          if (ordinal === undefined) return {};
          if (!prefix) return { index: ordinal + 1 };
          const first = groupStart(ordinal);
          const before = prefix[first / DIFF_FILE_GROUP] ?? 0;
          const page = await catalog.group(first, signal);
          const preceding = page
            .slice(0, ordinal - first)
            .filter(({ file }) => list.matches?.(file));
          return { index: before + preceding.length + 1 };
        } catch (error) {
          return { failure: comparisonReadFailure(error) };
        }
      })();
    },
    {
      unsettled: () => {
        if (!selected) return { index: 0 };
        if (list.entries) {
          const row = selectedEntryRow(list.entries, selected);
          return row.kind === "row" ? { index: row.index } : { hidden: true };
        }
        return { hidden: !list.matches?.({ path: selected }) };
      },
      settled: (value) => value,
    },
  );
  return { list, position };
}

/** Read by visible rank. A single rare match can skip many complete source groups. */
export function useFileEntries(
  list: List,
  first: number,
  last: number,
): {
  readonly at: (index: number) => DiffFileListEntry | undefined;
  readonly failure: Rows["failure"];
} {
  // Keep the preceding match at a page boundary so one folder run gets one heading.
  const start = Math.max(0, groupStart(Math.max(0, first - 1)) - 1);
  const end = Math.min(list.matchCount ?? 0, groupStart(Math.max(0, last - 1)) + DIFF_FILE_GROUP);
  const revision = useMemo(() => ({ start, end }), [start, end]);
  const { value } = useSubjectRead<Rows, Rows>(
    list,
    undefined,
    (_key, signal) => {
      const { catalog, matches, prefix } = list;
      if (!catalog || !matches || end <= start) return;
      return (async () => {
        const rows = new Map<number, DiffFileListEntry>();
        try {
          for (let rank = start; rank < end; ) {
            const group = prefix ? groupFor(prefix, rank) : Math.floor(rank / DIFF_FILE_GROUP);
            const base = group * DIFF_FILE_GROUP;
            const page = await catalog.group(base, signal);
            let at = prefix?.[group] ?? base;
            for (const [offset, { file, picture }] of page.entries()) {
              if (!matches(file)) continue;
              if (at >= rank && at < end)
                rows.set(at + 1, {
                  ...changedFileEntry(catalogFile(file, picture)),
                  ordinal: base + offset,
                });
              at++;
            }
            if (rank >= at) throw new Error("The filtered list has changed.");
            rank = at;
          }
          return { rows };
        } catch (error) {
          return { rows, failure: comparisonReadFailure(error) };
        }
      })();
    },
    { unsettled: () => ({}), settled: (value) => value },
    revision,
  );
  return {
    at: (index: number): DiffFileListEntry | undefined => {
      if (!index && list.catalog) return { kind: "all-files", fileCount: list.catalog.count };
      return list.entries?.[index] ?? value.rows?.get(index);
    },
    failure: value.failure,
  };
}

interface List {
  readonly entries?: readonly DiffFileListEntry[];
  readonly catalog?: FileCatalog;
  readonly matches?: ReturnType<typeof pathFilter>;
  readonly prefix?: readonly number[];
  readonly matchCount: number | undefined;
  readonly failure?: ReturnType<typeof comparisonReadFailure>;
}

interface Position {
  readonly index?: number;
  readonly hidden?: boolean;
  readonly failure?: ReturnType<typeof comparisonReadFailure>;
}

interface Rows {
  readonly rows?: ReadonlyMap<number, DiffFileListEntry>;
  readonly failure?: ReturnType<typeof comparisonReadFailure>;
}

function groupFor(prefix: readonly number[], rank: number): number {
  let low = 0;
  let high = prefix.length - 1;
  while (low + 1 < high) {
    const middle = Math.floor((low + high) / 2);
    if ((prefix[middle] ?? 0) <= rank) low = middle;
    else high = middle;
  }
  return low;
}
