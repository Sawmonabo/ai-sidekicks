import { useEffect, useMemo, useState, useSyncExternalStore } from "react";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { Clock } from "#renderer/lib/clock.js";
import { comparisonReadFailure } from "#renderer/services/daemon/session/comparison.js";
import { WindowFailure } from "../windows.js";
import { ReadScope } from "#renderer/lib/reads/scope.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { type HunkBatch, type DiffHunk, contextRanges } from "../hunk/bands.js";
import { projectFiles } from "../read-model.js";
import { fileCount, hasDiffLine, type ReviewLine, type DiffModel } from "../model.js";

/** Only mounted batches are substituted into the sparse comparison. */
export function useHunkWindows(
  model: DiffModel,
  folded?: ReadonlySet<string>,
): {
  readonly shown: DiffModel;
  readonly visible: Set<HunkBatch>;
  readonly held: Loaded;
  readonly retry: (batch: HunkBatch) => void;
} {
  const windows = useMemo(() => new Windows(), []);
  const held = useSyncExternalStore(windows.subscribe, windows.snapshot);
  const visible = new Set<HunkBatch>();
  // A directory supplies exact counts even when the viewport has scrolled past
  // the file. Its individual layout pages leave as soon as their rows unmount.
  for (const file of model.files) {
    const root = file.hunks[0]?.batch;
    if (root?.deferred && held.has(root) && !folded?.has(file.path)) visible.add(root);
  }
  useEffect(() => {
    windows.show(visible);
  });
  useEffect(() => () => windows.clear(), [windows]);
  const shown = useMemo(() => {
    if (!held.size) return model;
    function project(hunk: DiffHunk, context: boolean): DiffHunk | readonly DiffHunk[] {
      const loaded = hunk.batch && held.get(hunk.batch);
      if (!loaded) return hunk;
      return contextRanges(loaded, context, hunk).hunks.flatMap((child) => project(child, context));
    }
    return {
      ...model,
      files: model.files.map((file) => {
        if (!file.hunks.some((hunk) => hunk.batch && held.has(hunk.batch))) return file;
        return { ...file, hunks: file.hunks.flatMap((hunk) => project(hunk, !!file.gap)) };
      }),
    };
  }, [held, model]);
  return { shown, visible, held, retry: (batch: HunkBatch) => windows.retry(batch) };
}

/** Links into a summary can name hidden context. Resolve only the groups
 * the links address, sharing the viewport's read and retaining just membership. */
export function useHunkLines(
  model: DiffModel | undefined,
  lines: readonly (ReviewLine | undefined)[],
): {
  readonly matches: Membership["matches"];
  readonly failure: Membership["failure"];
  readonly retry: () => void;
} {
  const [revision, revise] = useState(0);
  const clock = useClock();
  const request = useMemo(() => {
    const groups = new Map<HunkBatch, number[]>();
    const outside = new Map<string, number[]>();
    const catalog = model && model.files.length < fileCount(model) ? model.catalog : undefined;
    const immediate = lines.map((line, index) => {
      if (!line || !model) return false;
      const file = model.files.find((item) => item.path === line.path);
      if (!file && catalog) {
        const pending = outside.get(line.path) ?? [];
        pending.push(index);
        outside.set(line.path, pending);
        return undefined;
      }
      return classify(groups, file?.hunks, line, index);
    });
    return { groups, immediate, outside, catalog };
  }, [lines, model]);
  const { value } = useSubjectRead<Membership, Membership>(
    request,
    undefined,
    (_key, signal) =>
      request.groups.size || request.outside.size
        ? resolveLines(request, lines, signal, clock)
        : undefined,
    { unsettled: () => ({ matches: request.immediate }), settled: (result) => result },
    revision,
  );
  return {
    matches: value.matches,
    failure: value.failure,
    retry: () => {
      for (const rejected of value.rejected ?? []) rejected.retry();
      revise((previous) => previous + 1);
    },
  };
}

interface Membership {
  readonly matches: readonly (boolean | undefined)[];
  readonly failure?: ReturnType<typeof comparisonReadFailure>;
  readonly rejected?: ReadonlySet<WindowFailure>;
}

async function resolveLines(
  request: {
    groups: ReadonlyMap<HunkBatch, readonly number[]>;
    outside: ReadonlyMap<string, readonly number[]>;
    catalog: DiffModel["catalog"];
    immediate: readonly (boolean | undefined)[];
  },
  lines: readonly (ReviewLine | undefined)[],
  signal: AbortSignal,
  clock: Clock,
) {
  const result = [...request.immediate];
  const rejected = new Set<WindowFailure>();
  let failure: ReturnType<typeof comparisonReadFailure> | undefined;
  function failed(error: unknown, mounted = false): void {
    if (signal.aborted) return;
    while (error instanceof WindowFailure) {
      // Mounted rows can still hold a rejected batch when the link retries.
      // Offscreen groups are dropped after this pass and reopen on demand.
      if (mounted) rejected.add(error);
      error = error.cause;
    }
    failure ??= comparisonReadFailure(error);
  }
  const membership = (): Membership => ({ matches: result, ...(failure && { failure, rejected }) });
  await resolveGroups(request.groups, result, lines, signal, (error) => failed(error, true));
  // Hosted conversations can name files far beyond the first patch window.
  // Keep one such file alive at a time and retain only line membership.
  const { catalog } = request;
  if (!catalog || !request.outside.size) return membership();
  const pending = new Map(request.outside);
  try {
    for await (const { first, files } of catalog.scan(clock, signal)) {
      for (const [offset, entry] of files.entries()) {
        const path = entry.file.path;
        const indices = pending.get(path);
        if (!indices) continue;
        pending.delete(path);
        const ordinal = first + offset;
        try {
          const file = (await projectFiles(catalog, ordinal, ordinal + 1, signal)).files[0];
          const groups = new Map<HunkBatch, number[]>();
          for (const index of indices) {
            const line = lines[index];
            if (line) result[index] = classify(groups, file?.hunks, line, index);
          }
          await resolveGroups(groups, result, lines, signal, failed);
        } catch (error) {
          failed(error);
          if (signal.aborted || catalog.comparison.lost.aborted) return membership();
        }
      }
      if (!pending.size) break;
    }
    for (const indices of pending.values()) for (const index of indices) result[index] = false;
  } catch (error) {
    failed(error);
  }
  return membership();
}

function classify(
  groups: Map<HunkBatch, number[]>,
  hunks: readonly DiffHunk[] | undefined,
  line: ReviewLine,
  index: number,
): boolean | undefined {
  const candidate = hunks?.find((hunk) => matches(hunk, line));
  if (!candidate?.batch) return Boolean(candidate);
  const positions = groups.get(candidate.batch) ?? [];
  positions.push(index);
  groups.set(candidate.batch, positions);
  return undefined;
}

async function resolveGroups(
  groups: ReadonlyMap<HunkBatch, readonly number[]>,
  result: (boolean | undefined)[],
  lines: readonly (ReviewLine | undefined)[],
  signal: AbortSignal,
  failed: (error: unknown) => void,
): Promise<void> {
  for (const [batch, indices] of groups) {
    if (signal.aborted) break;
    const scope = new ReadScope();
    try {
      const hunks = await batch.load(AbortSignal.any([signal, scope.openRound().signal]));
      const children = new Map<HunkBatch, number[]>();
      for (const index of indices) {
        const line = lines[index];
        if (line) result[index] = classify(children, hunks, line, index);
      }
      if (children.size) await resolveGroups(children, result, lines, signal, failed);
    } catch (error) {
      failed(error);
      if (batch.source.lost.aborted) break;
    } finally {
      scope.abandon();
    }
  }
}

function matches(hunk: DiffHunk, line: ReviewLine): boolean {
  return hasDiffLine(hunk, line.side === "added" ? "head" : "base", line.line);
}

type Loaded = ReadonlyMap<HunkBatch, readonly DiffHunk[] | false>;

class Windows {
  readonly #pending = new Map<HunkBatch, ReadScope>();
  #loaded: Loaded = new Map();
  #changed: (() => void) | undefined;
  public readonly subscribe = (changed: () => void) => {
    this.#changed = changed;
    return () => {
      this.#changed = undefined;
    };
  };
  public readonly snapshot = (): Loaded => this.#loaded;

  public show(visible: ReadonlySet<HunkBatch>): void {
    let next: Map<HunkBatch, readonly DiffHunk[] | false> | undefined;
    for (const [batch, scope] of this.#pending) {
      if (visible.has(batch)) continue;
      scope.abandon();
      this.#pending.delete(batch);
      if (this.#loaded.has(batch)) {
        next ??= new Map(this.#loaded);
        next.delete(batch);
      }
    }
    if (next) {
      this.#loaded = next;
      this.#changed?.();
    }
    for (const batch of visible) {
      if (!this.#pending.has(batch)) this.retry(batch);
    }
  }

  public retry(batch: HunkBatch): void {
    this.#pending.get(batch)?.abandon();
    if (this.#loaded.has(batch)) {
      const next = new Map(this.#loaded);
      next.delete(batch);
      this.#loaded = next;
      this.#changed?.();
    }
    const scope = new ReadScope();
    this.#pending.set(batch, scope);
    const round = scope.openRound();
    const publish = (hunks: readonly DiffHunk[] | false): void => {
      round.settle(() => {
        this.#loaded = new Map(this.#loaded).set(batch, hunks);
        this.#changed?.();
      });
    };
    void batch.load(round.signal).then(publish, () => publish(false));
  }

  public clear(): void {
    for (const scope of this.#pending.values()) scope.abandon();
    this.#pending.clear();
    this.#loaded = new Map();
  }
}
