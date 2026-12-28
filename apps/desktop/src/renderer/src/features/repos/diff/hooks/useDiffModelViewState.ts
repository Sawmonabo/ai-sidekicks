import { useLayoutEffect, useMemo, useState } from "react";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { comparisonReadFailure } from "#renderer/services/daemon/session/comparison.js";
import { PERSISTENCE_RECORD_BYTE_CAP } from "#renderer/store/persistence/caps.js";
import { wideHashOf } from "#renderer/lib/text/hash.js";
import { type ReviewHistory, type ReviewLayout, ReviewVisit } from "../history.js";
import { ReadScope } from "#renderer/lib/reads/scope.js";
import { contextRanges } from "../hunk/bands.js";
import { HunkLayouts, hunkBodyRowCount } from "../hunk/row-layout.js";
import { type FileNavigation, useCatalogWindow } from "./useCatalogWindow.js";
import { useFileSummary } from "./useFileSummary.js";
import { fileCount, type DiffFile, type DiffModel, type ReviewLine } from "../model.js";
import type { DiffViewMode } from "../line.js";
import { catalogFile, projectFiles } from "../read-model.js";
import type { ReviewAnnotations } from "../review.js";

/** Each deliberate press requests a fresh reveal, even of the same path. */
export interface ReviewJump {
  readonly path: string | undefined;
  readonly target?: ReviewLine | undefined;
  readonly end?: boolean;
  readonly saved?: ReviewLayout;
}

/** A reload can move any file, so only paths and line identities survive a read. */
export function useDiffModelViewState(
  initial: DiffModel,
  opening: ReviewAnnotations | undefined,
  history: ReviewHistory | undefined,
  key: string,
  screen: number | undefined,
  mode: DiffViewMode,
  probe: React.RefObject<HTMLDivElement | null>,
  size: number,
  paused: boolean,
): {
  readonly diff: DiffModel;
  readonly visit: ReviewVisit;
  readonly selectedFilePath: string | undefined;
  readonly jump: ReviewJump | undefined;
  readonly folded: ReadonlySet<string>;
  readonly navigation: FileNavigation;
  readonly review: ReviewAnnotations | undefined;
  readonly allFolded: Collective["all"];
  readonly defaultWidth: number;
  readonly failure: Collective["failure"];
  readonly selectFilePath: (
    path: string | undefined,
    target?: ReviewLine,
    ordinal?: number,
  ) => void;
  readonly toggleFile: (path: string) => void;
  readonly toggleAll: () => void;
} {
  const visit = useMemo(() => new ReviewVisit(history, key), [history, key]);
  const { model: diff, seek, viewport, stop, failure } = useCatalogWindow(initial);
  const [openingLayout] = useState(() => visit.layout);
  // Only the opening row index can place the saved point automatically.
  // A subsequent prefetch can make the file resident without positioning it.
  const [placedOnOpen] = useState(() =>
    diff.files.some((file) => wideHashOf([file.path]) === openingLayout["anchor"]),
  );
  const [parked, setParked] = useState<ReviewJump>();
  const [restored, setRestored] = useState(false);
  const [selected, setSelected] = useState<string>();
  const [jump, setJump] = useState<ReviewJump>();
  const [received, setReceived] = useState<ReviewJump>();
  const intent = opening?.requested ?? opening?.target;
  const request = useMemo<ReviewJump | undefined>(
    () =>
      intent || opening?.filePath
        ? { path: intent?.path ?? opening?.filePath, target: intent }
        : undefined,
    [intent, opening?.filePath, opening?.fileVisit],
  );
  const eligible = !intent || opening?.target === intent;
  const summary = useFileSummary(initial, visit, selected, probe, size);
  const selectedHash = selected && wideHashOf([selected]);
  const selectedFilePath =
    selectedHash &&
    summary.complete &&
    summary.targets.has(selectedHash) &&
    !summary.present.has(selectedHash)
      ? undefined
      : selected;
  const [defaults, setDefaults] = useState<Defaults>();
  if (!defaults && screen !== undefined) setDefaults({ screen, mode });
  const { value: folds, publish: change } = useSubjectScopedState<Folds>(
    initial,
    undefined,
    () => ({
      manual: new Map(),
      saved: visit.folds,
    }),
  );
  const measured = useDeferredFolds(diff, defaults, folds);
  const folded = useMemo(() => {
    const paths = new Set<string>();
    for (const file of diff.files)
      if (closed(file, folds, defaults, measured.paths)) paths.add(file.path);
    return paths;
  }, [diff, folds, defaults, measured.paths]);
  const collective = useAllFolded(initial, folds, defaults, folded.size === diff.files.length);
  const restoring = !restored && (!!openingLayout["anchor"] || !!request);

  function chooseFold(path: string, value: boolean): void {
    const hash = wideHashOf([path]);
    change((current) => {
      const manual = new Map(current.manual);
      manual.delete(hash);
      manual.set(hash, value);
      // Keep recent overrides first in the durable record. This also bounds
      // the active overrides when navigating a very large folded comparison.
      let bytes = 0;
      for (const key of [...manual.keys()].reverse()) {
        bytes += key.length + 9;
        if (bytes > PERSISTENCE_RECORD_BYTE_CAP) manual.delete(key);
      }
      return { ...current, manual };
    });
  }
  function select(destination: ReviewJump, file: DiffFile | undefined): void {
    setRestored(true);
    setSelected(file?.path);
    setJump(destination);
    if (file && (!defaults || file.hunks[0]?.batch?.deferred || closed(file, folds, defaults)))
      chooseFold(file.path, false);
  }
  function interrupt(): void {
    opening?.cancelPendingOpen();
    stop();
    setRestored(true);
    setReceived(request);
  }

  // Consuming a jump and checking its eligibility are separate. A refresh can
  // temporarily withdraw a verified target without creating another press.
  const pendingRequest = !paused && eligible && request !== received ? request : undefined;
  useLayoutEffect(() => {
    if (!pendingRequest?.path) return;
    return seek(opening?.ordinal ?? pendingRequest.path, (file) => {
      setReceived(pendingRequest);
      select(pendingRequest, file);
    });
  }, [pendingRequest, initial]);

  useLayoutEffect(() => {
    if (paused) {
      stop();
      setParked(jump);
      return;
    }
    if (pendingRequest) return;
    if (!request && received) {
      setReceived(undefined);
      if (jump === received) setJump(undefined);
    }
    if (restored || opening?.checking || !summary.complete) return;
    const anchor = openingLayout["anchor"];
    const saved = openingLayout["selected"];
    const path = typeof anchor === "string" ? summary.paths.get(anchor) : undefined;
    if (typeof saved === "string") setSelected(summary.paths.get(saved));
    if (path && !placedOnOpen) {
      seek(path, () => {
        setJump({ path, saved: openingLayout });
        setRestored(true);
      });
    } else setRestored(true);
  }, [
    request,
    received,
    pendingRequest,
    opening?.checking,
    restored,
    summary.complete,
    initial,
    paused,
  ]);

  useLayoutEffect(() => {
    if (!restored) return;
    if (selectedFilePath !== selected) setSelected(selectedFilePath);
    visit.rememberSelection(selectedFilePath && wideHashOf([selectedFilePath]));
  }, [visit, selected, selectedFilePath, restored]);

  useLayoutEffect(() => {
    if (!summary.complete && !folds.manual.size && folds.all === undefined) return;
    const changed: Record<string, boolean> = Object.fromEntries([...folds.manual].reverse());
    const present = new Set(summary.present);
    for (const hash of folds.manual.keys()) present.add(hash);
    if (folds.all !== undefined) {
      for (const hash of present) changed[hash] ??= folds.all;
      for (const hash of folds.resident ?? []) changed[hash] ??= folds.all;
      for (const hash of summary.bulk) changed[hash] ??= folds.all;
      for (const hash of Object.keys(changed)) present.add(hash);
    }
    const { anchor, selected } = visit.layout;
    if (typeof anchor === "string" && !summary.targets.has(anchor)) present.add(anchor);
    visit.rememberFiles(
      summary.complete ? present : undefined,
      typeof selected === "string" ? { selected } : {},
      changed,
    );
  }, [visit, summary.complete, summary.present, summary.targets, summary.bulk, folds]);

  const navigation: FileNavigation = {
    restoring,
    interrupt,
    viewport,
    neighbor: (ordinal) => {
      interrupt();
      seek(ordinal, (file) => {
        if (file) select({ path: file.path }, file);
      });
    },
    edge: (end) => {
      interrupt();
      seek(end ? fileCount(diff) - 1 : 0, () => setJump({ path: undefined, end }));
    },
  };
  return {
    diff,
    visit,
    selectedFilePath,
    jump: parked === jump ? undefined : jump,
    folded,
    navigation,
    review:
      opening && jump !== request
        ? { ...opening, filePath: undefined, target: undefined }
        : opening,
    allFolded: collective.all,
    defaultWidth: summary.width,
    failure: failure ?? summary.failure ?? measured.failure ?? collective.failure,
    selectFilePath: (path: string | undefined, target?: ReviewLine, ordinal?: number) => {
      interrupt();
      seek(ordinal ?? path ?? 0, (file) =>
        select({ path: file ? path : undefined, target }, path ? file : undefined),
      );
    },
    toggleFile: (path: string) => {
      interrupt();
      chooseFold(path, !folded.has(path));
    },
    toggleAll: () => {
      interrupt();
      change({
        ...folds,
        all: !collective.all,
        manual: new Map(),
        resident: diff.files.map((file) => wideHashOf([file.path])),
      });
    },
  };
}

interface Defaults {
  readonly screen: number;
  readonly mode: DiffViewMode;
}

interface Folds {
  readonly manual: ReadonlyMap<string, boolean>;
  readonly all?: boolean;
  readonly resident?: readonly string[];
  readonly saved: ReviewLayout;
}

interface Collective {
  readonly all: boolean | undefined;
  readonly failure?: ReturnType<typeof comparisonReadFailure>;
}

function choice(path: string, folds: Folds): boolean | undefined {
  const hash = wideHashOf([path]);
  const saved = folds.saved[hash];
  return folds.manual.get(hash) ?? folds.all ?? (typeof saved === "boolean" ? saved : undefined);
}

function closed(
  file: DiffFile,
  folds: Folds,
  defaults: Defaults | undefined,
  measured?: ReadonlySet<string>,
): boolean {
  return (
    choice(file.path, folds) ??
    (measured?.has(file.path) ||
      !!(defaults && initiallyFolded(file, defaults.screen, defaults.mode)))
  );
}

interface DeferredFolds {
  readonly paths: ReadonlySet<string>;
  readonly failure?: ReturnType<typeof comparisonReadFailure>;
}

// On a tall display the minimum row count may fit while the full file does not.
function useDeferredFolds(
  diff: DiffModel,
  defaults: Defaults | undefined,
  folds: Folds,
): DeferredFolds {
  const ambiguous = useMemo(
    () =>
      diff.files.filter(
        (file) =>
          defaults &&
          file.hunks[0]?.batch?.deferred &&
          choice(file.path, folds) === undefined &&
          !initiallyFolded(file, defaults.screen, defaults.mode),
      ),
    [diff, defaults, folds],
  );
  return useSubjectRead<DeferredFolds, DeferredFolds>(
    ambiguous,
    undefined,
    (_key, signal) => {
      if (!defaults || !ambiguous.length) return;
      return (async () => {
        const paths = new Set(ambiguous.map((file) => file.path));
        try {
          for (const file of ambiguous)
            if (!(await measureDeferred(file, defaults, signal))) paths.delete(file.path);
          return { paths };
        } catch (error) {
          return { paths, failure: comparisonReadFailure(error) };
        }
      })();
    },
    {
      unsettled: () => ({ paths: new Set(ambiguous.map((file) => file.path)) }),
      settled: (value) => value,
    },
  ).value;
}

async function measureDeferred(
  file: DiffFile,
  defaults: Defaults,
  signal: AbortSignal,
): Promise<boolean> {
  const root = file.hunks[0];
  if (!root?.batch?.deferred) return false;
  const scope = new ReadScope();
  try {
    const hunks = await root.batch.load(AbortSignal.any([signal, scope.openRound().signal]));
    return initiallyFolded(
      { ...file, hunks: contextRanges(hunks, !!file.gap, root).hunks },
      defaults.screen,
      defaults.mode,
    );
  } finally {
    scope.abandon();
  }
}

/** One open file decides the aggregate. Only an otherwise completely folded
 * window needs an offscreen reduction. Path rules need no layout at all. */
function useAllFolded(
  initial: DiffModel,
  folds: Folds,
  defaults: Defaults | undefined,
  local: boolean,
): Collective {
  const clock = useClock();
  const question = useMemo(
    () => ({ initial, folds, defaults, local }),
    [initial, folds, defaults, local],
  );
  const { catalog } = initial;
  const { value } = useSubjectRead<Collective, Collective>(
    question,
    undefined,
    (_key, signal) => {
      if (
        !catalog ||
        !defaults ||
        !local ||
        folds.all === true ||
        initial.files.length === catalog.count
      )
        return;
      return (async () => {
        try {
          for await (const { files, first } of catalog.scan(clock, signal)) {
            let projected: DiffModel | undefined;
            for (const [offset, entry] of files.entries()) {
              const selected = choice(entry.file.path, folds);
              if (selected === false) return { all: false };
              if (
                selected ||
                initiallyFolded(catalogFile(entry.file), defaults.screen, defaults.mode)
              )
                continue;
              if (!entry.bandCount) return { all: false };
              projected ??= await projectFiles(
                catalog,
                first,
                first + files.length,
                signal,
                catalog.current,
              );
              const file = projected.files[offset];
              if (
                !file ||
                (!closed(file, folds, defaults) && !(await measureDeferred(file, defaults, signal)))
              )
                return { all: false };
            }
          }
          return { all: true };
        } catch (error) {
          return { all: undefined, failure: comparisonReadFailure(error) };
        }
      })();
    },
    {
      unsettled: () => ({
        all: !local
          ? false
          : folds.all === true
            ? ![...folds.manual.values()].includes(false)
            : initial.files.length === fileCount(initial)
              ? true
              : undefined,
      }),
      settled: (result) => result,
    },
  );
  return value;
}

function initiallyFolded(file: DiffFile, screen: number, mode: DiffViewMode): boolean {
  if (
    /(?:^|\/)(?:[^/]+\.lock|package-lock\.json|npm-shrinkwrap\.json|pnpm-lock\.yaml|bun\.lockb)$/iu.test(
      file.path,
    )
  )
    return true;
  if (
    /(?:^|[./_-])(?:generated|__generated__|gen|g\.cs|pb\.go|min\.js)(?:[./_-]|$)/iu.test(file.path)
  )
    return true;
  if (
    file.hunks[0]?.lines
      .slice(0, 4)
      .some(
        (line) =>
          (line.headLineNumber ?? Infinity) <= 4 &&
          /(?:@generated\b|code generated .*do not edit|automatically generated file)/iu.test(
            line.segments[0]?.text ?? "",
          ),
      )
  )
    return true;
  if (
    file.counts &&
    !file.patchUnavailable &&
    Math.max(file.counts.insertions, file.counts.deletions) > screen
  )
    return true;
  const layouts = new HunkLayouts();
  let count = 0;
  for (const [index, hunk] of file.hunks.entries()) {
    // A type change can put the opening lines of the new file in the second hunk.
    if (hunk.batch?.band.generated || hunk.pages?.geometry.generated) return true;
    if (
      hunk.gap ||
      hunk.precedingContext.length ||
      (!file.gap && index > 0 && hunk.fragment === undefined)
    )
      count++;
    if (hunk.batch) {
      count += hunk.batch.length(mode === "split", !!file.gap);
      if (count > screen) return true;
      continue;
    }
    if ((hunk.pages ?? hunk.lines).length > (screen - count) * (mode === "split" ? 2 : 1))
      return true;
    const body = hunk.pages ?? hunk.lines;
    count += hunkBodyRowCount(layouts.for(body, mode));
    if (hunk.pages) count += layouts.extras(hunk.pages, mode)?.total ?? 0;
    if (count > screen) return true;
  }
  return false;
}
