import { useMemo } from "react";
import { DIFF_FILE_GROUP } from "@ai-sidekicks/contracts/git/local";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { wideHashOf } from "#renderer/lib/text/hash.js";
import { comparisonReadFailure } from "#renderer/services/daemon/session/comparison.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { PERSISTENCE_RECORD_BYTE_CAP } from "#renderer/store/persistence/caps.js";
import type { ReviewVisit } from "../history.js";
import { changedFileEntry } from "../file-entries.js";
import { fileCount, type DiffModel, type DiffFile } from "../model.js";
import { catalogFile } from "../read-model.js";

/** Width and restored membership share a pass. Retain only targeted names and
 * as many bulk fold choices as could fit the existing session record. */
export function useFileSummary(
  initial: DiffModel,
  visit: ReviewVisit,
  selected: string | undefined,
  probe: React.RefObject<HTMLDivElement | null>,
  size: number,
): Summary & { readonly targets: ReadonlySet<string> } {
  const clock = useClock();
  const { catalog } = initial;
  const opening = useMemo(() => {
    const saved = visit.layout;
    const wanted = new Set([...Object.keys(visit.folds), ...Object.keys(saved)]);
    const targets = new Set(
      [saved["anchor"], saved["selected"]].filter(
        (hash): hash is string => typeof hash === "string",
      ),
    );
    if (selected) targets.add(wideHashOf([selected]));
    return { wanted, targets };
  }, [initial, visit, size]);
  const { value } = useSubjectRead<Summary, Summary>(
    opening,
    undefined,
    async (_key, signal) => {
      const result = summary();
      function include(files: readonly DiffFile[]): void {
        for (const file of files) {
          const key = wideHashOf([file.path]);
          if (opening.wanted.has(key) || opening.targets.has(key)) result.present.add(key);
          if (opening.targets.has(key)) result.paths.set(key, file.path);
          if (result.bytes < PERSISTENCE_RECORD_BYTE_CAP) {
            result.bulk.push(key);
            result.bytes += key.length + 9;
          }
        }
        if (probe.current) result.width = Math.max(result.width, measure(probe.current, files));
      }
      try {
        if (catalog && initial.files.length !== fileCount(initial)) {
          for await (const group of catalog.scan(clock, signal)) {
            include(group.files.map((entry) => catalogFile(entry.file, entry.picture)));
          }
        } else {
          for (let i = 0; i < initial.files.length; i += DIFF_FILE_GROUP)
            include(initial.files.slice(i, i + DIFF_FILE_GROUP));
        }
        result.complete = true;
      } catch (error) {
        result.failure = comparisonReadFailure(error);
      }
      return result;
    },
    { unsettled: summary, settled: (result) => result },
  );
  return { ...value, targets: opening.targets };
}

interface Summary {
  readonly present: Set<string>;
  readonly paths: Map<string, string>;
  readonly bulk: string[];
  bytes: number;
  width: number;
  complete: boolean;
  failure?: ReturnType<typeof comparisonReadFailure>;
}

function summary(): Summary {
  return { present: new Set(), paths: new Map(), bulk: [], bytes: 0, width: 0, complete: false };
}

/** The browser measures one group with the list's actual faces, gaps and padding.
 * Batch writes before layout and discard the invisible rows immediately. */
function measure(probe: HTMLDivElement, files: readonly DiffFile[]): number {
  const span = (className: string, text = ""): HTMLSpanElement => {
    const element = probe.ownerDocument.createElement("span");
    element.className = className;
    element.textContent = text;
    return element;
  };
  const rows = files.map((file) => {
    const entry = changedFileEntry(file);
    const row = span("meridian-diff-files__entry");
    row.append(span("meridian-file-path", entry.path));
    if (entry.turn !== undefined) row.append(span("", entry.turn));
    if (entry.stepName) row.append(span("meridian-diff__step-mark", entry.stepName));
    if (entry.changeNotes) row.append(span("meridian-diff-files__change", entry.changeNotes));
    if (entry.counts) {
      const counts = span("meridian-diff-files__counts");
      const figure = "meridian-figure meridian-figure--derived";
      counts.append(span(figure, entry.counts.insertions), span(figure, entry.counts.deletions));
      row.append(counts);
    }
    return row;
  });
  probe.replaceChildren(...rows);
  const width = Math.max(0, ...rows.map((row) => row.getBoundingClientRect().width));
  probe.replaceChildren();
  return width;
}
