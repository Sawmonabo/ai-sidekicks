import { useLayoutEffect, useMemo, useState } from "react";
import { wideHashOf } from "#renderer/lib/text/hash.js";
import { type ReviewHistory, ReviewVisit } from "../history.js";
import { HunkLayouts, hunkBodyRowCount } from "../hunk/row-layout.js";
import type { DiffFile, DiffModel, DiffViewMode } from "../model.js";
import type { ReviewAnnotations, ReviewLine } from "../review.js";

/** Each deliberate press requests a fresh reveal, even of the same path. */
export interface ReviewJump {
  readonly path: string | undefined;
  readonly target?: ReviewLine | undefined;
}

/** A reload can move any file, so only paths and line identities survive a read. */
export function useDiffModelViewState(
  diff: DiffModel,
  opening: ReviewAnnotations | undefined,
  history: ReviewHistory | undefined,
  key: string,
  screen: number | undefined,
  mode: DiffViewMode,
): {
  readonly visit: ReviewVisit;
  readonly review: ReviewAnnotations | undefined;
  readonly selectedFilePath: string | undefined;
  readonly jump: ReviewJump | undefined;
  readonly folded: ReadonlySet<string>;
  selectFilePath(path: string | undefined, target?: ReviewLine): void;
  toggleFile(path: string): void;
  toggleAll(): void;
} {
  const visit = useMemo(() => new ReviewVisit(history, key), [history, key]);
  const paths = useMemo(
    () => new Map(diff.files.map((file) => [wideHashOf([file.path]), file.path])),
    [diff],
  );
  const request = useMemo<ReviewJump | undefined>(
    () =>
      opening?.target || opening?.filePath
        ? { path: opening.target?.path ?? opening.filePath, target: opening.target }
        : undefined,
    [opening?.target, opening?.filePath, opening?.fileVisit],
  );
  const [reading, setReading] = useState<Reading>(() => {
    const saved = visit.layout;
    const selected = saved["selected"];
    const choices = new Map<string, boolean>();
    return {
      choices,
      selected: typeof selected === "string" ? paths.get(selected) : undefined,
      jump: undefined,
    };
  });
  const [received, setReceived] = useState<ReviewJump>();
  function select(jump: ReviewJump): void {
    setReading((current) => ({
      jump,
      selected: jump.path,
      choices: jump.path ? new Map(current.choices).set(jump.path, false) : current.choices,
    }));
  }
  // Apply a new link before drawing its rows. A refresh retains the same visit and
  // cannot replay the link over a later manual fold, move or file selection.
  if (received !== request) {
    setReceived(request);
    if (request) select(request);
    else if (reading.jump === received) setReading({ ...reading, jump: undefined });
  }
  const review =
    opening && reading.jump !== request
      ? { ...opening, filePath: undefined, target: undefined }
      : opening;
  const selectedFilePath =
    reading.selected && paths.has(wideHashOf([reading.selected])) ? reading.selected : undefined;
  // Auto-fold is an opening choice. Moving tips, changing the layout or
  // measuring a wrapped line again cannot close an already open file.
  const [defaults, setDefaults] = useState<ReadonlyMap<string, boolean>>(() => new Map());
  const visibleDefaults = useMemo(() => {
    if (screen === undefined) return defaults;
    const selected = new Map<string, boolean>();
    for (const file of diff.files) {
      const saved = visit.folds[wideHashOf([file.path])];
      const choice =
        defaults.get(file.path) ??
        (typeof saved === "boolean" ? saved : initiallyFolded(file, screen, mode));
      selected.set(file.path, choice);
    }
    return selected;
  }, [screen, diff, visit, mode, defaults]);
  useLayoutEffect(() => {
    if (
      visibleDefaults.size !== defaults.size ||
      [...visibleDefaults.keys()].some((key) => !defaults.has(key))
    )
      setDefaults(visibleDefaults);
  }, [defaults, visibleDefaults]);
  const folded = useMemo(
    () =>
      new Set(
        diff.files
          .filter((file) => reading.choices.get(file.path) ?? visibleDefaults.get(file.path))
          .map((file) => file.path),
      ),
    [diff, reading.choices, visibleDefaults],
  );
  useLayoutEffect(() => {
    const live = new Map<string, boolean>();
    const saved: Record<string, boolean> = {};
    for (const [id, path] of paths) {
      const choice = reading.choices.get(path);
      if (choice === undefined) continue;
      saved[id] = choice;
      live.set(path, choice);
    }
    visit.rememberFiles(
      paths,
      selectedFilePath ? { selected: wideHashOf([selectedFilePath]) } : {},
      saved,
    );
    if (live.size !== reading.choices.size || reading.selected !== selectedFilePath) {
      setReading({ ...reading, choices: live, selected: selectedFilePath });
    }
  }, [visit, paths, reading, selectedFilePath]);
  return {
    visit,
    review,
    selectedFilePath,
    jump: reading.jump?.path && !selectedFilePath ? undefined : reading.jump,
    folded,
    selectFilePath: (path, target) => select({ path, target }),
    toggleFile: (path) =>
      setReading((current) => ({
        ...current,
        choices: new Map(current.choices).set(path, !folded.has(path)),
      })),
    toggleAll: () =>
      setReading((current) => ({
        ...current,
        choices: new Map(diff.files.map(({ path }) => [path, folded.size !== diff.files.length])),
      })),
  };
}

interface Reading {
  readonly jump: ReviewJump | undefined;
  readonly selected: string | undefined;
  readonly choices: ReadonlyMap<string, boolean>;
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
  const layouts = new HunkLayouts();
  let count = 0;
  for (const [index, hunk] of file.hunks.entries()) {
    // A type change can put the opening lines of the new file in the second hunk.
    if (hunk.batch?.band.generated || hunk.pages?.geometry.generated) return true;
    if (hunk.gap || hunk.precedingContext.length || (!file.gap && index > 0)) count++;
    if (hunk.batch && !hunk.pages) {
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
