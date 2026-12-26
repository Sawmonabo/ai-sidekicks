import { useEffect, useMemo, useSyncExternalStore } from "react";
import { ReadScope } from "#renderer/lib/reads/scope.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { type HunkBatch, expandBatch } from "../hunk/bands.js";
import { hasDiffLine, type DiffHunk, type DiffModel } from "../model.js";
import type { ReviewLine } from "../review.js";

/** Only mounted batches are substituted into the sparse comparison. */
export function useHunkWindows(model: DiffModel) {
  const windows = useMemo(() => new Windows(), []);
  const held = useSyncExternalStore(windows.subscribe, windows.snapshot);
  const visible = new Set<HunkBatch>();
  useEffect(() => {
    windows.show(visible);
  });
  useEffect(() => () => windows.clear(), [windows]);
  const shown = useMemo(() => {
    if (!held.size) return model;
    return {
      ...model,
      files: model.files.map((file) => {
        if (!file.hunks.some((hunk) => hunk.batch && held.has(hunk.batch))) return file;
        return {
          ...file,
          hunks: file.hunks.flatMap((hunk) => {
            const loaded = hunk.batch && held.get(hunk.batch);
            return loaded ? expandBatch(hunk, loaded, Boolean(file.gap)) : hunk;
          }),
        };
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
): readonly (boolean | undefined)[] {
  const request = useMemo(() => {
    const groups = new Map<HunkBatch, number[]>();
    const immediate = lines.map((line, index) => {
      if (!line || !model) return false;
      const candidate = model.files
        .find((file) => file.path === line.path)
        ?.hunks.find((hunk) => matches(hunk, line));
      if (!candidate?.batch) return Boolean(candidate);
      const positions = groups.get(candidate.batch) ?? [];
      positions.push(index);
      groups.set(candidate.batch, positions);
      return undefined;
    });
    return { groups, immediate };
  }, [lines, model]);
  const { value } = useSubjectRead<
    readonly (boolean | undefined)[],
    readonly (boolean | undefined)[]
  >(
    request,
    undefined,
    (_key, signal) => (request.groups.size ? resolveLines(request, lines, signal) : undefined),
    { unsettled: () => request.immediate, settled: (result) => result },
  );
  return value;
}

async function resolveLines(
  request: {
    groups: ReadonlyMap<HunkBatch, readonly number[]>;
    immediate: readonly (boolean | undefined)[];
  },
  lines: readonly (ReviewLine | undefined)[],
  signal: AbortSignal,
) {
  const result = [...request.immediate];
  for (const [batch, indices] of request.groups) {
    if (signal.aborted) break;
    const scope = new ReadScope();
    try {
      const hunks = await batch.load(AbortSignal.any([signal, scope.openRound().signal]));
      for (const index of indices) {
        const line = lines[index];
        if (line) result[index] = hunks.some((hunk) => matches(hunk, line));
      }
    } catch {
      // A failed read is not proof of a standalone path.
      if (batch.source.lost.aborted) break;
    } finally {
      scope.abandon();
    }
  }
  return result;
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
